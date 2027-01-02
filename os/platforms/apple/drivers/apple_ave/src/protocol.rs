//! Clean-room `AVE` (`t8132`) live hardware mailbox boot, shared-memory ring encoder, and doorbell protocol.
//!
//! Strictly implements the factual hardware specification documented in
//! `docs/hw-specs/apple-m4-ave-avd.md` §9 (verified on owned `t8132` hardware across H.264 & HEVC).
#![forbid(unsafe_code)]

use crate::encoder::{AveCodec, AveEncodeJob, AveRateControl, AveSessionConfig};
use crate::regs::AveError;
use makepad_os_core::drv::{Clock, DmaMem, Mmio};

/// `AVE` host-to-firmware boot/IPC mailbox (`ave.reg[2]`) offsets (`§9.1`, `§9.2`).
pub const AVE_MBOX_DOORBELL: u32 = 0x000c;
pub const AVE_MBOX_STATUS: u32 = 0x0010;
pub const AVE_MBOX_MSG0: u32 = 0x0018;
pub const AVE_MBOX_MSG1: u32 = 0x001c;
pub const AVE_MBOX_MSG2: u32 = 0x0020;
pub const AVE_MBOX_MSG3: u32 = 0x0024;
pub const AVE_MBOX_AUX0: u32 = 0x0028;
pub const AVE_MBOX_AUX1: u32 = 0x002c;
pub const AVE_MBOX_READY: u32 = 0x0034;
pub const AVE_MBOX_GATE: u32 = 0x0118;

/// `AVE` coprocessor CPU control (`ave.reg[1]`) offsets (`§9.1`, `§9.2`).
pub const AVE_CPU_TIMEBASE_HZ: u32 = 0x0036_0020;
pub const AVE_CPU_TICK_COUNTER: u32 = 0x0037_8000;
pub const AVE_CPU_CTRL: u32 = 0x0060_0044;
pub const AVE_CPU_STATUS: u32 = 0x0060_0048;
pub const AVE_CPU_BOOT_CFG: u32 = 0x0060_0400;
pub const AVE_CPU_BOOT_EN: u32 = 0x0060_0808;

/// `AVE` fabric clock/QoS (`ave.reg[4]`) offsets (`§9.2`).
pub const AVE_FABRIC_CLK_EN: u32 = 0x0000_0100;
pub const AVE_FABRIC_CLK0: u32 = 0x0000_0104;
pub const AVE_FABRIC_CLK1: u32 = 0x0000_0108;
pub const AVE_FABRIC_IDLE_GATE: u32 = 0x0000_400c;

/// Live-verified `t8132` `ave.reg[4]` fabric QoS & sub-block ungate table (`run40_ave_h264.log`).
const AVE_FABRIC_QOS_TABLE: &[(u32, u32)] = &[
    (0x0000, 0x8000_001b),
    (0x0004, 0x800c_000d),
    (0x0008, 0x800c_000d),
    (0x000c, 0x800c_000d),
    (0x0010, 0x8001_0003),
    (0x0014, 0x8001_0003),
    (0x0018, 0x8000_0011),
    (0x001c, 0x8000_0020),
    (0x0020, 0x8010_0010),
    (0x0024, 0x8018_0008),
    (0x0028, 0x8008_0004),
    (0x002c, 0x8008_0004),
    (0x0030, 0x8000_0015),
    (0x0034, 0x8000_000f),
    (0x0038, 0x8000_000f),
    (0x0100, 0x0000_00ff),
    (0x0108, 0x0004_1331),
    (0x0304, 0x0404_0000),
    (0x0314, 0xc000_0140),
    (0x031c, 0xc000_05a0),
    (0x0324, 0xc000_05a0),
    (0x0338, 0x0005_0020),
    (0x033c, 0x000a_0030),
    (0x0408, 0x0010_0031),
    (0x0748, 0x0020_0000),
    (0x0848, 0x0018_0030),
    (0x0948, 0x0100_0018),
    (0x0b00, 0x7fff_ffff),
    (0x0b04, 0x0000_0101),
    (0x4008, 0x0000_0000),
    (0x400c, 0x0000_0000),
    (0x4014, 0x0000_0000),
    (0x4018, 0x0000_0000),
    (0x401c, 0x0000_0001),
    (0x4020, 0x0000_0001),
    (0x4024, 0x0000_0001),
    (0x4028, 0x0000_0001),
    (0x402c, 0x0000_0001),
    (0x4030, 0x0000_0001),
    (0x4034, 0x0000_0001),
];

/// Applies the live-verified `ave.reg[4]` fabric clock, QoS, and sub-block ungate defaults before
/// booting `AVE` firmware (`§9.2`).
pub fn init_ave_fabric_qos(fabric: &impl Mmio) {
    fabric.w32(AVE_FABRIC_CLK0, fabric.r32(AVE_FABRIC_CLK0) | 1);
    fabric.w32(AVE_FABRIC_CLK1, fabric.r32(AVE_FABRIC_CLK1) | 1);
    for &(off, val) in AVE_FABRIC_QOS_TABLE {
        fabric.w32(off, val);
    }
}

/// Live-verified `t8132` `ave.reg[0] + 0x0dc724..=0x0dc868` per-client AXI QoS credit weights
/// captured from owned `t8132` hardware (`run40_ave_h264.log`, `§9.9.2`).
const AVE_CORE_QOS_WEIGHTS: &[u32; 82] = &[
    0x00, 0x00, 0x03, 0x03, 0x02, 0x02, 0x02, 0x02, // +0x724..+0x740
    0x04, 0x04, 0x00, 0x00, 0x04, 0x04, 0x03, 0x03, // +0x744..+0x760
    0x01, 0x01, 0x05, 0x05, 0x05, 0x05, 0x04, 0x04, // +0x764..+0x780
    0x00, 0x00, 0x10, 0x10, 0x01, 0x01, 0x02, 0x02, // +0x784..+0x7a0
    0x02, 0x02, 0x04, 0x04, 0x06, 0x06, 0x06, 0x06, // +0x7a4..+0x7c0
    0x01, 0x01, 0x00, 0x00, 0x0b, 0x0b, 0x01, 0x01, // +0x7c4..+0x7e0
    0x01, 0x01, 0x05, 0x05, 0x03, 0x03, 0x08, 0x08, // +0x7e4..+0x800
    0x03, 0x03, 0x0a, 0x0a, 0x00, 0x00, 0x09, 0x09, // +0x804..+0x820
    0x09, 0x09, 0x1e, 0x1e, 0x00, 0x00, 0x01, 0x01, // +0x824..+0x840
    0x06, 0x06, 0x07, 0x07, 0x01, 0x01, 0x0e, 0x0e, // +0x844..+0x860
    0x04, 0x04,                                     // +0x864..+0x868
];

/// Applies the required `ave.reg[0] + 0x0dc000` core AXI/QoS arbiter, 40-client port enables, and
/// non-zero per-client AXI credit weights observed before `AVE` CPU release (`§9.7`, `§9.9.2`).
pub fn init_ave_core_qos(qos_page: &impl Mmio) {
    qos_page.w32(0x0004, 0x0000_1000);
    qos_page.w32(0x0014, 0x0000_0000);
    qos_page.w32(0x0400, 0x000a_2901);
    for off in (0x0404..=0x04a0).step_by(4) {
        qos_page.w32(off, 0x0000_0001);
    }
    qos_page.w32(0x04a4, 0x0000_0000);
    for (idx, &val) in AVE_CORE_QOS_WEIGHTS.iter().enumerate() {
        qos_page.w32(0x0724 + (idx as u32) * 4, val);
    }
    qos_page.w32(0x0400, 0x000a_2903);
    qos_page.w32(0x0000, 0x0000_0101);
}

/// Writes a little-endian `u64` into `DmaMem` using two 4-byte writes (high word first so bit 0
/// never flips before the upper 32 bits are visible) so 4-byte-aligned fields (`+0x00dc`
/// `fw_heap_dva`, channel descriptor `+0x4c` `ring_fw_va`) work on every `DmaMem` backend.
#[inline]
pub fn write_u64_le(mem: &impl DmaMem, off: usize, val: u64) {
    mem.w32(off + 4, (val >> 32) as u32);
    mem.w32(off, val as u32);
}

/// Reads a little-endian `u64` from `DmaMem` using two 4-byte reads (4-byte alignment safe).
#[inline]
pub fn read_u64_le(mem: &impl DmaMem, off: usize) -> u64 {
    u64::from(mem.r32(off)) | (u64::from(mem.r32(off + 4)) << 32)
}

fn zero_dma(mem: &impl DmaMem, off: usize, len: usize) {
    const ZEROS: [u8; 64] = [0u8; 64];
    let mut done = 0usize;
    while done < len {
        let step = (len - done).min(ZEROS.len());
        mem.write(off + done, &ZEROS[..step]);
        done += step;
    }
}

/// Detailed diagnostic snapshot from [`boot_ave_firmware_diag`] when debugging bare-metal boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AveBootDiag {
    pub reached_stage: u8,
    pub stage3_msg: [u32; 4],
    pub stage4a_msg: [u32; 4],
    pub stage4b_msg: [u32; 4],
    pub ready_reg: u32,
}

/// Verified `AVE` protocol magic, shared-heap layout, chip ID, and command opcodes (`§9.2`–`§9.6`).
pub const AVE_BOOT_MAGIC: u32 = 0x0804_2006;
pub const AVE_CPU_CTRL_RUN: u32 = 0x0000_0010;
pub const AVE_CPU_STATUS_HALTED: u32 = 0x0000_006e;
pub const AVE_RING_HEAP_BYTES: u32 = 0x0140_0000; // 20 MiB
pub const AVE_RING_SLOT_STRIDE: usize = 0x5000;
pub const AVE_RING_BOOT_STRUCT_OFF: usize = 0x0000_00c0;
pub const AVE_RING_BOOT_STRUCT_CLEAR_LEN: usize = 0x0000_0050;
pub const AVE_RING_SHARE_MEM_OFF: usize = 0x0001_4000;
pub const AVE_RING_SHARE_MEM_BYTES: u32 = 0x0001_0000; // 64 KiB
pub const AVE_RING_IPC_CH_OFF: usize = 0x0002_8000;
pub const AVE_FW_HEAP_DEFAULT_BYTES: u32 = 0x000c_0000; // 768 KiB
pub const AVE_CHIP_ID_T8132: u32 = 0x18;
pub const AVE_CODED_HEADER_BYTES: usize = 0x0000_baa8;

pub const AVE_CMD_CONFIG: u16 = 1;
pub const AVE_CMD_HALT: u16 = 2;
pub const AVE_CMD_OPEN: u16 = 3;
pub const AVE_CMD_CLOSE: u16 = 4;
pub const AVE_CMD_START_AVC: u16 = 6;
pub const AVE_CMD_STOP: u16 = 7;
pub const AVE_CMD_PROCESS_AVC: u16 = 8;
pub const AVE_CMD_COMPLETE: u16 = 9;
pub const AVE_CMD_FLUSH: u16 = 10;

pub const AVE_CMD_HEADER_BYTES: u32 = 0x0048;
pub const AVE_CMD_CONFIG_BYTES: u32 = 0x0078;
pub const AVE_CMD_START_AVC_BYTES: u32 = 0x3180;
pub const AVE_CMD_PROCESS_AVC_BYTES: u32 = 0x63d8;
pub const AVE_MCC_DSID_T8132: u32 = 0x12;
pub const AVE_TIMESCALE_HZ: u32 = 14_400_000;
pub const AVE_BS_SLOT_BYTES: u32 = 0x0007_4000;
pub const AVE_HDR_SLOT_BYTES: u32 = 0x0000_c000;

pub const AVE_DB_BOOT: u32 = 0x1;
pub const AVE_DB_CMD: u32 = 0x2;
pub const AVE_DB_ASYNC_ACK: u32 = 0x8;

/// Result of completing the 5-stage `AVE` firmware boot handshake (`§9.2`, `§9.4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveFwBootReply {
    pub num_channels: u32,
    pub fw_info_off: u32,
    pub ch_entry_size: u32,
    pub scratch_bytes: u32,
    pub boot_fw_va_base: u64,
    pub ipc_ch_buf_fw_va: u64,
    pub fw_ring_b_size: u32,
}

/// One parsed `AVE` IPC channel descriptor from `ring_iova + 0x28000` (`§9.5`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveIpcChannel {
    pub name: [u8; 16],
    pub name_len: u8,
    pub direction: u32,
    pub doorbell_bit: u32,
    pub num_entries: u32,
    pub ring_fw_va: u64,
    pub ring_off: usize,
    pub cursor: u32,
}

impl AveIpcChannel {
    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..usize::from(self.name_len)]
    }

    pub fn ring_end_off(&self) -> usize {
        self.ring_off.saturating_add((self.num_entries as usize).saturating_mul(0x40))
    }
}

/// One received completion message popped from the `"IO_T2H"` ownership-bit ring (`§9.5`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveIpcRxMsg {
    pub fw_va: u64,
    pub ring_off: usize,
    pub status: i32,
    pub size: u32,
    pub meta: u32,
}

/// Lock-free 64-byte ownership-bit `AVE` IPC ring engine (`"IO"` TX + `"IO_T2H"` RX, `§9.5`).
#[derive(Clone, Copy, Debug)]
pub struct AveIpcEngine {
    pub boot_fw_va_base: u64,
    pub tx: AveIpcChannel,
    pub rx: AveIpcChannel,
    pub channel_count: usize,
    pub channels: [Option<AveIpcChannel>; 8],
}

impl AveIpcEngine {
    /// Parses the firmware-populated channel descriptor table at `ring_iova + 0x28000` and
    /// initializes every `"IO"` TX ring slot to host-owned (`owner_bit = 1`), leaving `"IO_T2H"`
    /// untouched (`§9.5`).
    pub fn from_boot(ring: &impl DmaMem, boot: &AveFwBootReply) -> Result<Self, AveError> {
        let count = (boot.num_channels as usize).min(8);
        let stride = (boot.ch_entry_size as usize).max(0x100);
        if count == 0 || ring.len() < AVE_RING_IPC_CH_OFF + count * stride {
            return Err(AveError::RtkitProtocol);
        }
        let mut channels = [None; 8];
        let mut tx: Option<AveIpcChannel> = None;
        let mut rx: Option<AveIpcChannel> = None;
        for (i, slot) in channels.iter_mut().take(count).enumerate() {
            let base = AVE_RING_IPC_CH_OFF + i * stride;
            let mut raw_name = [0u8; 16];
            ring.read(base, &mut raw_name);
            let name_len = raw_name.iter().position(|&b| b == 0).unwrap_or(raw_name.len()) as u8;
            let direction = ring.r32(base + 0x40);
            let doorbell_bit = ring.r32(base + 0x44);
            let num_entries = ring.r32(base + 0x48);
            let ring_fw_va = read_u64_le(ring, base + 0x4c);
            let ring_off_u64 = ring_fw_va.checked_sub(boot.boot_fw_va_base).ok_or(AveError::RtkitProtocol)?;
            let ring_off = usize::try_from(ring_off_u64).map_err(|_| AveError::RtkitProtocol)?;
            let ring_bytes = (num_entries as usize).checked_mul(0x40).ok_or(AveError::RtkitProtocol)?;
            if num_entries == 0 || doorbell_bit >= 32 || ring_off + ring_bytes > ring.len() {
                return Err(AveError::RtkitProtocol);
            }
            let ch = AveIpcChannel {
                name: raw_name,
                name_len,
                direction,
                doorbell_bit,
                num_entries,
                ring_fw_va,
                ring_off,
                cursor: 0,
            };
            if ch.name_bytes() == b"IO" && direction == 0 {
                tx = Some(ch);
            } else if ch.name_bytes() == b"IO_T2H" && direction == 1 {
                rx = Some(ch);
            }
            *slot = Some(ch);
        }
        let tx = tx.ok_or(AveError::RtkitProtocol)?;
        let rx = rx.ok_or(AveError::RtkitProtocol)?;

        // TX init: host owns every slot (`owner_bit = 1`), zero size & meta.
        for i in 0..tx.num_entries as usize {
            let off = tx.ring_off + i * 0x40;
            ring.w64(off + 0x08, 0);
            ring.w64(off + 0x10, 0);
            ring.w64(off, 1);
        }

        Ok(Self { boot_fw_va_base: boot.boot_fw_va_base, tx, rx, channel_count: count, channels })
    }

    /// Returns a 64 KiB-aligned command-payload base offset inside `ring` guaranteed to lie beyond
    /// the boot struct, share buffer, channel table, and all firmware IPC rings.
    pub fn safe_cmd_base_off(&self) -> usize {
        let mut end = AVE_RING_IPC_CH_OFF + self.channel_count.saturating_mul(0x100);
        for ch in self.channels[..self.channel_count].iter().flatten() {
            end = end.max(ch.ring_end_off());
        }
        end.max(0x0020_0000).next_multiple_of(0x1_0000)
    }

    /// Submits one command payload located at `ring + cmd_ring_off` (`cmd_size` bytes) over `"IO"`.
    pub fn send_cmd(
        &mut self,
        ring: &impl DmaMem,
        mbox: &impl Mmio,
        cmd_ring_off: usize,
        cmd_size: u32,
        clock: &impl Clock,
        timeout_ns: u64,
    ) -> Result<(), AveError> {
        if (cmd_ring_off & 3) != 0 || cmd_ring_off.saturating_add(cmd_size as usize) > ring.len() {
            return Err(AveError::InvalidSurface);
        }
        let slot_off = self.tx.ring_off + (self.tx.cursor as usize) * 0x40;
        let tx_mask = 1u32 << self.tx.doorbell_bit;
        let start = clock.now_ns();
        while (ring.r64(slot_off) & 1) == 0 {
            let st = mbox.r32(AVE_MBOX_STATUS);
            if (st & tx_mask) != 0 {
                mbox.w32(AVE_MBOX_STATUS, tx_mask);
            }
            if clock.now_ns().saturating_sub(start) >= timeout_ns {
                return Err(AveError::Timeout);
            }
            clock.wait(10_000);
        }
        let cmd_fw_va = self.boot_fw_va_base.wrapping_add(cmd_ring_off as u64);
        ring.w64(slot_off + 0x08, u64::from(cmd_size));
        ring.w64(slot_off + 0x10, 0);
        // Atomic 64-bit ownership transfer (`bit 0 = 0`) so FW never sees a torn 32-bit pointer.
        ring.w64(slot_off, cmd_fw_va);
        self.tx.cursor = (self.tx.cursor + 1) % self.tx.num_entries;
        mbox.w32(AVE_MBOX_DOORBELL, tx_mask);
        Ok(())
    }

    /// Waits for and pops the next completion message from `"IO_T2H"`, returning the slot to
    /// firmware and echoing the RX doorbell (`§9.5`).
    pub fn recv_reply(
        &mut self,
        ring: &impl DmaMem,
        mbox: &impl Mmio,
        clock: &impl Clock,
        timeout_ns: u64,
    ) -> Result<AveIpcRxMsg, AveError> {
        let tx_mask = 1u32 << self.tx.doorbell_bit;
        let rx_mask = 1u32 << self.rx.doorbell_bit;
        let slot_off = self.rx.ring_off + (self.rx.cursor as usize) * 0x40;
        let start = clock.now_ns();
        loop {
            let st = mbox.r32(AVE_MBOX_STATUS);
            if (st & (tx_mask | rx_mask)) != 0 {
                mbox.w32(AVE_MBOX_STATUS, st & (tx_mask | rx_mask));
            }
            let w0 = ring.r64(slot_off);
            if (w0 & 1) == 0 {
                let fw_va = w0 & !3u64;
                let size = ring.r64(slot_off + 0x08) as u32;
                let meta = ring.r64(slot_off + 0x10) as u32;
                let ring_off = fw_va
                    .checked_sub(self.boot_fw_va_base)
                    .and_then(|d| usize::try_from(d).ok())
                    .filter(|&o| o <= ring.len().saturating_sub(0x44))
                    .ok_or(AveError::RtkitProtocol);
                let status = ring_off.map(|off| ring.r32(off + 0x40) as i32);
                // Preserve `fw_va` bits `[63:2]` when returning the `"IO_T2H"` slot to firmware:
                // firmware reclaims/frees the reply buffer pointer from `slot[+0x00] & !3` on `DB = 0x8`.
                ring.w64(slot_off, w0 | 1);
                self.rx.cursor = (self.rx.cursor + 1) % self.rx.num_entries;
                mbox.w32(AVE_MBOX_DOORBELL, rx_mask);
                return Ok(AveIpcRxMsg { fw_va, ring_off: ring_off?, status: status?, size, meta });
            }
            if clock.now_ns().saturating_sub(start) >= timeout_ns {
                return Err(AveError::Timeout);
            }
            clock.wait(2_000);
        }
    }

    /// Submits a command payload at `ring + cmd_ring_off` and waits for its `"IO_T2H"` reply,
    /// returning `(reply_descriptor, status_i32_at_plus_0x40)`.
    pub fn submit_and_wait(
        &mut self,
        ring: &impl DmaMem,
        mbox: &impl Mmio,
        cmd_ring_off: usize,
        cmd_size: u32,
        clock: &impl Clock,
        timeout_ns: u64,
    ) -> Result<(AveIpcRxMsg, i32), AveError> {
        self.send_cmd(ring, mbox, cmd_ring_off, cmd_size, clock, timeout_ns)?;
        let rx = self.recv_reply(ring, mbox, clock, timeout_ns)?;
        Ok((rx, rx.status))
    }
}

/// Decoded per-frame output metadata parsed from `pCodedHeader` (`0xbaa8` B, `§9.6`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveCodedFrameInfo {
    pub frame_num: u32,
    pub frame_status: u32,
    pub dropped: bool,
    pub num_slices: u32,
    pub total_bytes: u32,
}

/// Parses `pCodedHeader` (`0xbaa8` B) after `Process_AVC` completes (`§9.6`).
pub fn parse_coded_header(hdr: &impl DmaMem, codec: AveCodec) -> Result<AveCodedFrameInfo, AveError> {
    if hdr.len() < 0x340 {
        return Err(AveError::InvalidSurface);
    }
    let frame_num = hdr.r32(0x0a8);
    let frame_status = hdr.r32(0x0ac);
    let dropped = frame_status == 4;
    let valid_status = frame_status <= 4 || frame_status == 6;
    let num_slices = hdr.r32(0x118);
    if !valid_status || num_slices > 32 {
        return Err(AveError::RtkitProtocol);
    }
    let mut total_bytes = 0u32;
    for i in 0..num_slices as usize {
        let base = 0x120 + i * 0x10;
        total_bytes = total_bytes.saturating_add(hdr.r32(base));
        if codec == AveCodec::Hevc {
            total_bytes = total_bytes.saturating_add(hdr.r32(base + 0x08));
        }
    }
    Ok(AveCodedFrameInfo { frame_num, frame_status, dropped, num_slices, total_bytes })
}

/// Writes the IOP-level `Config(1)` (`0x78` B) startup command submitted as `TX #0` right after
/// `AVE_MBOX_READY == 1`, before `Open(3)` and `Start_AVC(6)` (`§9.11`).
pub fn write_ave_config_cmd(
    ring: &impl DmaMem,
    off: usize,
    timestamp: u64,
    mcc_dsid: u32,
) -> Result<(), AveError> {
    if off + AVE_CMD_CONFIG_BYTES as usize > ring.len() {
        return Err(AveError::InvalidSurface);
    }
    zero_dma(ring, off, AVE_CMD_CONFIG_BYTES as usize);
    ring.w32(off + 0x00, u32::from(AVE_CMD_CONFIG));
    ring.w32(off + 0x20, 0xffff_ffff);
    write_u64_le(ring, off + 0x30, 0x002d_c6c0);
    write_u64_le(ring, off + 0x38, timestamp.max(1));
    ring.w32(off + 0x48, 0x0001_0100);
    ring.w32(off + 0x60, mcc_dsid);
    Ok(())
}

/// Writes the IOP-level `Halt(2)` (`0x48` B) teardown command submitted after `Stop(7)` and
/// `Close(4)` before writing `MSG0 = 0, DOORBELL = 2` (`§9.14.3`).
pub fn write_ave_halt_cmd(ring: &impl DmaMem, off: usize, timestamp: u64) -> Result<(), AveError> {
    if off + AVE_CMD_HEADER_BYTES as usize > ring.len() {
        return Err(AveError::InvalidSurface);
    }
    zero_dma(ring, off, AVE_CMD_HEADER_BYTES as usize);
    ring.w32(off + 0x00, u32::from(AVE_CMD_HALT));
    ring.w32(off + 0x20, 0xffff_ffff);
    write_u64_le(ring, off + 0x30, 0x002d_c6c0);
    write_u64_le(ring, off + 0x38, timestamp.max(1));
    Ok(())
}

/// Writes one `Complete(9)` (`0x48` B) command flushing buffered lookahead frames (`§9.12`, `§9.13`).
pub fn write_ave_complete_cmd(
    ring: &impl DmaMem,
    off: usize,
    session_handle: u64,
    codec: AveCodec,
    timestamp: u64,
) -> Result<(), AveError> {
    write_ave_cmd_header(ring, off, AVE_CMD_COMPLETE, u32::from(AVE_CMD_COMPLETE), 0x3e8, session_handle, codec, 0x36)?;
    ring.w32(off + 0x24, 0);
    ring.w32(off + 0x2c, match codec {
        AveCodec::H264 => 0x0140,
        AveCodec::Hevc => 0x0020,
    });
    write_u64_le(ring, off + 0x38, timestamp.max(1));
    Ok(())
}

/// Writes the common 72-byte (`0x48`) `AVE` channel command header (`§9.6`, `§9.11`).
#[allow(clippy::too_many_arguments)]
pub fn write_ave_cmd_header(
    ring: &impl DmaMem,
    off: usize,
    opcode: u16,
    sub_cmd: u32,
    cookie: u64,
    session_handle: u64,
    codec: AveCodec,
    flags: u32,
) -> Result<(), AveError> {
    if off + AVE_CMD_HEADER_BYTES as usize > ring.len() {
        return Err(AveError::InvalidSurface);
    }
    zero_dma(ring, off, AVE_CMD_HEADER_BYTES as usize);
    let codec_id = match codec {
        AveCodec::H264 => 1u32,
        AveCodec::Hevc => 2u32,
    };
    ring.w32(off + 0x00, u32::from(opcode));
    write_u64_le(ring, off + 0x08, cookie);
    write_u64_le(ring, off + 0x10, session_handle);
    ring.w32(off + 0x18, 1);
    ring.w32(off + 0x1c, codec_id);
    ring.w32(off + 0x20, sub_cmd);
    ring.w32(off + 0x24, 0xc8);
    ring.w32(off + 0x28, flags);
    ring.w32(off + 0x2c, 0x01e0);
    write_u64_le(ring, off + 0x30, 0x05a0_6e00);
    write_u64_le(ring, off + 0x38, 0x06a8_0000u64.wrapping_add(cookie));
    Ok(())
}

/// DART-mapped working buffers attached to an active `AVE` encode session (`§9.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveSessionBuffers {
    pub scratch_iova: u64,
    pub scratch_len: u32,
    pub state_iova: u64,
    pub state_len: u32,
    pub recon_y_iovas: [u64; 2],
    pub recon_meta_iovas: [u64; 2],
    pub me_pool_iovas: [u64; 3],
    pub aux_pool_iovas: [u64; 3],
    pub qp_map_iova: u64,
    pub meta_iova: u64,
    pub hdr_out_iova: u64,
}

fn wait_status_bits(mbox: &impl Mmio, clock: &impl Clock, mask: u32, timeout_ns: u64) -> Result<u32, AveError> {
    let start = clock.now_ns();
    loop {
        let st = mbox.r32(AVE_MBOX_STATUS);
        if (st & mask) != 0 {
            return Ok(st);
        }
        if clock.now_ns().saturating_sub(start) >= timeout_ns {
            return Err(AveError::Timeout);
        }
        clock.wait(25_000);
    }
}

/// Stage-1 52-byte `AVE` boot config parameters (`§9.10`), mapping `chip_id` to firmware
/// `dev_id` (`t8132 = 0x1a`, `t6040 = 0x1b`, `t6041 = 0x1c`) and SVE core topology.
pub const AVE_FW_LOG_BYTES: u32 = 0x0002_0200; // 128 KiB body + 512 B header (matches macOS)
pub const AVE_STAGE1_DEV_ID_T8132: u32 = 0x1a;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveStage1Config {
    pub core_id: u32,
    /// `None` for a chip without a known device ID: the config is then refused.
    pub dev_id: Option<u32>,
    pub sve_num: u32,
    pub num_per_group: u32,
    pub dev_sub_id_flag: u64,
    pub active_mcc_tier: u32,
    pub fw_log_mask: u32,
}

impl AveStage1Config {
    /// The `AVE` Stage-1 config of an Apple chip ID (`§9.10`).
    pub const fn for_chip(chip: u16, fw_log_mask: u32) -> Self {
        let (dev_id, sve_num) = match chip {
            0x8132 => (Some(AVE_STAGE1_DEV_ID_T8132), 1u32),
            0x6040 => (Some(0x1b), 1),
            0x6041 => (Some(0x1c), 2),
            _ => (None, 0),
        };
        Self {
            core_id: 0,
            dev_id,
            sve_num,
            num_per_group: sve_num,
            dev_sub_id_flag: (1u64 << sve_num) - 1,
            active_mcc_tier: 0,
            fw_log_mask,
        }
    }
}

/// Populates the 52-byte Stage-1 `AVE` boot config struct (`§9.10`) inside `cfg_mem` at `cfg_off`
/// and initializes the `0x20200`-byte `FwLog` buffer (`fw_log_dva`) before CPU release.
/// Writes nothing and returns `MissingHardware` for a chip without a known device ID.
pub fn init_ave_stage1_config(
    cfg: &AveStage1Config,
    log_mem: &impl DmaMem,
    fw_log_dva: u64,
    cfg_mem: &impl DmaMem,
    cfg_off: usize,
) -> Result<(), AveError> {
    let dev_id = cfg.dev_id.ok_or(AveError::MissingHardware)?;
    if log_mem.len() < AVE_FW_LOG_BYTES as usize || cfg_off + 0x40 > cfg_mem.len() {
        return Err(AveError::InvalidSurface);
    }
    zero_dma(log_mem, 0, 0x200);
    log_mem.w32(0, AVE_FW_LOG_BYTES);
    zero_dma(cfg_mem, cfg_off, 0x40);
    cfg_mem.w32(cfg_off + 0x00, cfg.core_id);
    cfg_mem.w32(cfg_off + 0x04, dev_id);
    cfg_mem.w32(cfg_off + 0x08, cfg.sve_num);
    cfg_mem.w32(cfg_off + 0x0c, cfg.num_per_group);
    write_u64_le(cfg_mem, cfg_off + 0x10, cfg.dev_sub_id_flag);
    cfg_mem.w32(cfg_off + 0x18, cfg.active_mcc_tier);
    write_u64_le(cfg_mem, cfg_off + 0x20, fw_log_dva);
    cfg_mem.w32(cfg_off + 0x28, AVE_FW_LOG_BYTES);
    cfg_mem.w32(cfg_off + 0x30, cfg.fw_log_mask);
    Ok(())
}

/// Executes the live-verified 5-stage `AVE` firmware boot handshake (`§9.2`, `§9.4`) over
/// `ave.reg[4]` (fabric), `ave.reg[1]` (coprocessor CPU), `ave.reg[2]` (mailbox), and the 20 MiB
/// `ring` DMA buffer (populating the 44-byte Stage-4b boot-init struct at `ring + 0x00c0`).
/// Pass `stage1_cfg_dva = Some(dva)` to hand firmware a Stage-1 `FwLog` config struct (`§9.9.3`);
/// `None` passes `ring_iova`.
#[allow(clippy::too_many_arguments)]
pub fn boot_ave_firmware(
    fabric: &impl Mmio,
    cpu: &impl Mmio,
    mbox: &impl Mmio,
    ring: &impl DmaMem,
    ring_iova: u64,
    fw_heap_dva: u64,
    fw_heap_size: u32,
    chip_id: u32,
    clock: &impl Clock,
    timeout_ns: u64,
) -> Result<AveFwBootReply, AveError> {
    let mut diag = AveBootDiag::default();
    boot_ave_firmware_diag(
        fabric,
        cpu,
        mbox,
        ring,
        ring_iova,
        None,
        fw_heap_dva,
        fw_heap_size,
        chip_id,
        clock,
        timeout_ns,
        &mut diag,
    )
}

/// Same 5-stage `AVE` firmware boot handshake as [`boot_ave_firmware`], recording every stage's
/// `MSG0..3` words in `diag` and optionally binding a Stage-1 `FwLog` config struct (`§9.9.3`).
#[allow(clippy::too_many_arguments)]
pub fn boot_ave_firmware_diag(
    fabric: &impl Mmio,
    cpu: &impl Mmio,
    mbox: &impl Mmio,
    ring: &impl DmaMem,
    ring_iova: u64,
    stage1_cfg_dva: Option<u64>,
    fw_heap_dva: u64,
    fw_heap_size: u32,
    chip_id: u32,
    clock: &impl Clock,
    timeout_ns: u64,
    diag: &mut AveBootDiag,
) -> Result<AveFwBootReply, AveError> {
    *diag = AveBootDiag::default();
    if ring.len() < AVE_RING_IPC_CH_OFF + 0x200 || fw_heap_dva == 0 || fw_heap_size == 0 {
        return Err(AveError::InvalidSurface);
    }

    // Stage 1: fabric clocks, QoS, and mailbox ungate.
    init_ave_fabric_qos(fabric);
    mbox.w32(AVE_MBOX_GATE, 0);
    diag.reached_stage = 1;

    // Stage 2: write pre-boot mailbox (magic + Stage-1 config DVA) and release coprocessor CPU.
    let cfg_dva = stage1_cfg_dva.unwrap_or(ring_iova);
    mbox.w32(AVE_MBOX_MSG0, AVE_BOOT_MAGIC);
    mbox.w32(AVE_MBOX_MSG1, cfg_dva as u32);
    mbox.w32(AVE_MBOX_MSG2, (cfg_dva >> 32) as u32);
    cpu.w32(AVE_CPU_BOOT_EN, 1);
    cpu.w32(AVE_CPU_CTRL, 0);
    cpu.w32(AVE_CPU_BOOT_CFG, 0x1_0000);
    cpu.w32(AVE_CPU_CTRL, AVE_CPU_CTRL_RUN);
    diag.reached_stage = 2;

    // Stage 3: firmware ready reply (`+0x10` bit 0) -> supply 20 MiB shared ring heap.
    wait_status_bits(mbox, clock, AVE_DB_BOOT, timeout_ns)?;
    mbox.w32(AVE_MBOX_STATUS, AVE_DB_BOOT);
    let num_channels = mbox.r32(AVE_MBOX_MSG0);
    let fw_info_off = mbox.r32(AVE_MBOX_MSG1);
    let ch_entry_size = mbox.r32(AVE_MBOX_MSG2);
    let scratch_bytes = mbox.r32(AVE_MBOX_MSG3);
    diag.stage3_msg = [num_channels, fw_info_off, ch_entry_size, scratch_bytes];
    diag.reached_stage = 3;

    mbox.w32(AVE_MBOX_AUX0, 0);
    mbox.w32(AVE_MBOX_AUX1, 0);
    mbox.w32(AVE_MBOX_MSG0, ring_iova as u32);
    mbox.w32(AVE_MBOX_MSG1, (ring_iova >> 32) as u32);
    mbox.w32(AVE_MBOX_MSG2, AVE_RING_HEAP_BYTES);
    mbox.w32(AVE_MBOX_MSG3, 0);
    mbox.w32(AVE_MBOX_DOORBELL, AVE_DB_BOOT);

    // Stage 4a: firmware maps `ring_iova` into `boot_fw_va_base`; host populates 44-byte boot-init
    // struct at `ring_iova + 0x00c0` (`§9.4`) and replies with `boot_fw_va_base + 0x00c0`.
    wait_status_bits(mbox, clock, AVE_DB_BOOT, timeout_ns)?;
    mbox.w32(AVE_MBOX_STATUS, AVE_DB_BOOT);
    let fw_va_lo = mbox.r32(AVE_MBOX_MSG0);
    let fw_va_hi = mbox.r32(AVE_MBOX_MSG1);
    diag.stage4a_msg = [fw_va_lo, fw_va_hi, mbox.r32(AVE_MBOX_MSG2), mbox.r32(AVE_MBOX_MSG3)];
    diag.reached_stage = 4;

    let boot_fw_va_base = (u64::from(fw_va_hi) << 32) | u64::from(fw_va_lo);
    let ch_table_bytes = (num_channels.max(2) as usize)
        .saturating_mul((ch_entry_size.max(0x100)) as usize)
        .min(ring.len().saturating_sub(AVE_RING_IPC_CH_OFF));
    zero_dma(ring, AVE_RING_BOOT_STRUCT_OFF, AVE_RING_BOOT_STRUCT_CLEAR_LEN);
    zero_dma(ring, AVE_RING_SHARE_MEM_OFF, AVE_RING_SHARE_MEM_BYTES as usize);
    zero_dma(ring, AVE_RING_IPC_CH_OFF, ch_table_bytes);

    let ipc_ch_buf_fw_va = boot_fw_va_base.wrapping_add(AVE_RING_IPC_CH_OFF as u64);
    let share_mem_fw_va = boot_fw_va_base.wrapping_add(AVE_RING_SHARE_MEM_OFF as u64);
    write_u64_le(ring, AVE_RING_BOOT_STRUCT_OFF, 0);
    write_u64_le(ring, AVE_RING_BOOT_STRUCT_OFF + 0x08, ipc_ch_buf_fw_va);
    write_u64_le(ring, AVE_RING_BOOT_STRUCT_OFF + 0x10, share_mem_fw_va);
    ring.w32(AVE_RING_BOOT_STRUCT_OFF + 0x18, AVE_RING_SHARE_MEM_BYTES);
    write_u64_le(ring, AVE_RING_BOOT_STRUCT_OFF + 0x1c, fw_heap_dva);
    ring.w32(AVE_RING_BOOT_STRUCT_OFF + 0x24, fw_heap_size);
    ring.w32(AVE_RING_BOOT_STRUCT_OFF + 0x28, chip_id);

    let boot_struct_fw_va = boot_fw_va_base.wrapping_add(AVE_RING_BOOT_STRUCT_OFF as u64);
    mbox.w32(AVE_MBOX_MSG0, boot_struct_fw_va as u32);
    mbox.w32(AVE_MBOX_MSG1, (boot_struct_fw_va >> 32) as u32);
    mbox.w32(AVE_MBOX_MSG2, 0);
    mbox.w32(AVE_MBOX_MSG3, 0);
    mbox.w32(AVE_MBOX_DOORBELL, AVE_DB_BOOT);

    // Stage 4b: firmware populates channel descriptor table at `ring_iova + 0x28000` and signals.
    wait_status_bits(mbox, clock, AVE_DB_BOOT, timeout_ns)?;
    mbox.w32(AVE_MBOX_STATUS, AVE_DB_BOOT);
    let fw_ch_lo = mbox.r32(AVE_MBOX_MSG0);
    let fw_ch_hi = mbox.r32(AVE_MBOX_MSG1);
    let fw_ring_b_size = mbox.r32(AVE_MBOX_MSG2);
    diag.stage4b_msg = [fw_ch_lo, fw_ch_hi, fw_ring_b_size, mbox.r32(AVE_MBOX_MSG3)];
    diag.reached_stage = 5;

    mbox.w32(AVE_MBOX_MSG3, AVE_BOOT_MAGIC);
    let start = clock.now_ns();
    while mbox.r32(AVE_MBOX_MSG3) != 0 {
        if clock.now_ns().saturating_sub(start) >= timeout_ns {
            return Err(AveError::Timeout);
        }
        clock.wait(25_000);
    }
    diag.ready_reg = mbox.r32(AVE_MBOX_READY);
    if diag.ready_reg == 0 {
        return Err(AveError::RtkitProtocol);
    }
    diag.reached_stage = 6;

    Ok(AveFwBootReply {
        num_channels,
        fw_info_off,
        ch_entry_size,
        scratch_bytes,
        boot_fw_va_base,
        ipc_ch_buf_fw_va: (u64::from(fw_ch_hi) << 32) | u64::from(fw_ch_lo),
        fw_ring_b_size,
    })
}

/// Cleanly shuts down the `AVE` firmware (`Halt(2)` or `MSG0 = 0, DB = 2`) and gates fabric
/// clocks (`§9.2` Stage 5, `§9.14.3`). Always gates mailbox and fabric clocks before returning.
pub fn shutdown_ave_firmware(
    fabric: &impl Mmio,
    cpu: &impl Mmio,
    mbox: &impl Mmio,
    clock: &impl Clock,
    timeout_ns: u64,
) -> Result<(), AveError> {
    let is_halted = || {
        (cpu.r32(AVE_CPU_STATUS) & 0xff) == AVE_CPU_STATUS_HALTED
            && mbox.r32(AVE_MBOX_MSG0) == AVE_BOOT_MAGIC
    };
    let mut halted = is_halted();
    if !halted {
        mbox.w32(AVE_MBOX_MSG0, 0);
        mbox.w32(AVE_MBOX_DOORBELL, AVE_DB_CMD);
        let start = clock.now_ns();
        while clock.now_ns().saturating_sub(start) < timeout_ns {
            if is_halted() {
                halted = true;
                break;
            }
            clock.wait(100_000);
        }
    }
    mbox.w32(AVE_MBOX_STATUS, 0);
    mbox.w32(AVE_MBOX_GATE, 1);
    fabric.w32(AVE_FABRIC_CLK0, fabric.r32(AVE_FABRIC_CLK0) & !1);
    fabric.w32(AVE_FABRIC_CLK1, fabric.r32(AVE_FABRIC_CLK1) & !1);
    if halted { Ok(()) } else { Err(AveError::Timeout) }
}

/// Writes the global channel header (`ring_iova + 0x0000`) directly into `DmaMem` with zero allocation (`§9.3`).
pub fn write_ave_channel_header(
    ring: &impl DmaMem,
    codec: AveCodec,
    boot: &AveFwBootReply,
    scratch_iova: u64,
    scratch_len: u32,
) -> Result<(), AveError> {
    if ring.len() < 0x200 {
        return Err(AveError::InvalidSurface);
    }
    let (profile_tag, codec_id) = match codec {
        AveCodec::H264 => (0x0au32, 1u32),
        AveCodec::Hevc => (0x14u32, 2u32),
    };
    ring.w32(0x0000, 9);
    ring.w32(0x0008, 1000);
    ring.w32(0x0010, profile_tag);
    ring.w32(0x0018, 1);
    ring.w32(0x001c, codec_id);
    ring.w32(0x0020, 9);
    write_u64_le(ring, 0x00c8, boot.ipc_ch_buf_fw_va);
    write_u64_le(ring, 0x00d0, boot.ipc_ch_buf_fw_va.wrapping_sub(0x14000));
    ring.w32(0x00d8, AVE_RING_SHARE_MEM_BYTES);
    write_u64_le(ring, 0x00dc, scratch_iova);
    ring.w32(0x00e4, scratch_len);
    ring.w32(0x0140, 1);
    ring.w32(0x0160, 0xffff_ffff);
    Ok(())
}

/// Returns the `t8132` `Start_AVC +0x2938` 1-based `LevelEnum` and corresponding ITU-T H.264
/// `level_idc` for `(width, height, fps)` (`§9.14.2`, `§9.15.2`).
pub const fn ave_h264_level(width: u32, height: u32, fps: u32) -> (u32, u32) {
    let mb_w = (width.saturating_add(15) / 16) as u64;
    let mb_h = (height.saturating_add(15) / 16) as u64;
    let mbs_per_frame = mb_w * mb_h;
    let mbs_per_sec = mbs_per_frame * (if fps == 0 { 30 } else { fps }) as u64;
    if mbs_per_frame <= 1_620 && mbs_per_sec <= 40_500 {
        (9, 30)
    } else if mbs_per_frame <= 3_600 && mbs_per_sec <= 108_000 {
        (10, 31)
    } else if mbs_per_frame <= 5_120 && mbs_per_sec <= 216_000 {
        (11, 32)
    } else if mbs_per_frame <= 8_192 && mbs_per_sec <= 245_760 {
        (12, 40)
    } else if mbs_per_frame <= 8_704 && mbs_per_sec <= 522_240 {
        (14, 42)
    } else if mbs_per_frame <= 36_864 && mbs_per_sec <= 983_040 {
        (16, 51)
    } else if mbs_per_frame <= 36_864 && mbs_per_sec <= 2_073_600 {
        (17, 52)
    } else if mbs_per_frame <= 139_264 && mbs_per_sec <= 4_177_920 {
        (18, 60)
    } else if mbs_per_frame <= 139_264 && mbs_per_sec <= 8_355_840 {
        (19, 61)
    } else {
        (20, 62)
    }
}

/// Resolution-scaled working-buffer sizes and sub-offsets for `Start_AVC(6)` on `t8132` (`§9.14.1`).
///
/// All 11 buffer groups match live `640×368` telemetry byte-for-byte and scale deterministically
/// to `1920×1080` (`1920×1088` aligned, `37.75 MiB`) and 4K.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveStartAvcLayout {
    pub aligned_w: u32,
    pub aligned_h: u32,
    pub state_bytes: u32,
    pub recon_y_data_bytes: u32,
    pub recon_y_hdr_bytes: u32,
    pub recon_c_hdr_bytes: u32,
    pub recon_c_data_bytes: u32,
    pub recon_y_data_off: u32,
    pub recon_slot_alloc: u32,
    pub lfs_ref_field_bytes: u32,
    pub lfs_ref_slot_alloc: u32,
    pub lfs_result_bytes: u32,
    pub coded_data_slot_bytes: u32,
    pub coded_hdr_slot_bytes: u32,
    pub colocated_slot_bytes: u32,
    pub src_neighbor_info_bytes: u32,
    pub src_neighbor_pixel_bytes: u32,
    pub src_neighbor_data_bytes: u32,
    pub ec_data_bytes: u32,
    pub ec_hdr_bytes: u32,
    pub ec_slot_alloc: u32,
}

impl AveStartAvcLayout {
    const fn align_16k(n: u32) -> u32 {
        (n + 0x3fff) & !0x3fff
    }

    /// Computes exact `t8132` H.264 8-bit 4:2:0 working-buffer sizes for visible `(width, height)`.
    pub const fn for_resolution(width: u32, height: u32) -> Self {
        let w = (width + 15) & !15;
        let h = (height + 15) & !15;
        let mb_w = w >> 4;
        let mb_h = h >> 4;

        // Recon compressed Y + UV surfaces & metadata headers (`+0x0390/+0x03a0`, 2 pairs).
        let tx = (w + 31) >> 5;
        let ty = (h + 0x23) >> 5;
        let y_data = (((w + 31) << 5) & !0x3ff) * ty;
        let tx_clz = if tx > 1 { (tx - 1).leading_zeros() } else { 31 };
        let ty_clz = if ty > 1 { (ty - 1).leading_zeros() } else { 31 };
        let y_shift = 64u32.wrapping_sub(tx_clz + ty_clz) & 31;
        let y_hdr = ((32u32 << y_shift) + 0x7f) & !0x7f;

        let cw = w >> 1;
        let ch = h >> 1;
        let cx = (cw + 15) >> 4;
        let cy = (ch + 0x13) >> 4;
        let c_data = (((((cw << 5) + 0x1e0) & !0x1ff) * cy) + 0x7f) & !0x7f;
        let cx_clz = if cx > 1 { (cx - 1).leading_zeros() } else { 31 };
        let cy_clz = if cy > 1 { (cy - 1).leading_zeros() } else { 31 };
        let c_shift = 64u32.wrapping_sub(cx_clz + cy_clz) & 31;
        let c_hdr = ((8u32 << c_shift) + 0x7f) & !0x7f;

        let recon_y_data_off = y_hdr + c_hdr;
        let recon_slot_alloc = Self::align_16k(recon_y_data_off + y_data + c_data);

        // LFSRef (`+0x07d0/+0x07f0`, 2 slots).
        let lfs_w = (mb_w + 3) >> 2;
        let lfs_h = ((h << 4) + 0x3f0) & !0xff;
        let lfs_ref_field_bytes = (((lfs_h * lfs_w) + 0x1ff) & !0x1ff) << 1;
        let lfs_ref_slot_alloc = Self::align_16k(lfs_ref_field_bytes);

        // LFSResult (`+0x0c10`, 1 slot).
        let lfs_res_raw = ((((((w + 31) >> 5) * 0xa0) + 0x3f) & !0x3f) * ((h + 63) >> 6) + 0x400) << 2;
        let lfs_result_bytes = Self::align_16k(lfs_res_raw);

        // CodedData (`+0x0d50[0..2]`, 3 bitstream slots) & CodedHeader (`+0x0f50[0..2]`, 3 slots).
        let frame_yuv = w * h * 3 / 2;
        let min_yuv = 640 * 480 * 3 / 2;
        let coded_data_slot_bytes = Self::align_16k(if frame_yuv > min_yuv { frame_yuv } else { min_yuv });
        let coded_hdr_slot_bytes = AVE_HDR_SLOT_BYTES;

        // Colocated (`+0x1130[0..1]`, 2 slots).
        let colocated_slot_bytes = Self::align_16k((mb_w * mb_h) << 7);

        // SrcNeighborInfo / Pixel / Data (`+0x1350`, `+0x1390`, `+0x13d0`).
        let nb_base = ((w + 15) >> 2) & !3;
        let info_raw = nb_base << 6;
        let pix_raw = nb_base << 8;
        let data_raw = mb_w * 56;
        let src_neighbor_info_bytes = Self::align_16k(if info_raw > 0x4000 { info_raw } else { 0x4000 });
        let src_neighbor_pixel_bytes = Self::align_16k(if pix_raw > 0x4000 { pix_raw } else { 0x4000 });
        let src_neighbor_data_bytes = Self::align_16k(if data_raw > 0x4000 { data_raw } else { 0x4000 });

        // EntropyCoding (`+0x1410..+0x15c8`, 8 pairs).
        let ec_data_bytes = (((w << 6) + 0x3c0) & !0x3ff) * ((mb_h + 3) >> 2);
        let ec_hdr_bytes = (h + 0x7f) & !0x7f;
        let ec_slot_alloc = Self::align_16k(ec_data_bytes + ec_hdr_bytes);

        Self {
            aligned_w: w,
            aligned_h: h,
            state_bytes: 0x13_c000,
            recon_y_data_bytes: y_data,
            recon_y_hdr_bytes: y_hdr,
            recon_c_hdr_bytes: c_hdr,
            recon_c_data_bytes: c_data,
            recon_y_data_off,
            recon_slot_alloc,
            lfs_ref_field_bytes,
            lfs_ref_slot_alloc,
            lfs_result_bytes,
            coded_data_slot_bytes,
            coded_hdr_slot_bytes,
            colocated_slot_bytes,
            src_neighbor_info_bytes,
            src_neighbor_pixel_bytes,
            src_neighbor_data_bytes,
            ec_data_bytes,
            ec_hdr_bytes,
            ec_slot_alloc,
        }
    }

    /// Total 16 KiB-aligned backing bytes for the internal pool (excluding the 3 external
    /// `CodedData` and 3 `CodedHeader` buffers).
    pub const fn internal_pool_bytes(&self) -> usize {
        (self.state_bytes as usize)
            + 2 * (self.recon_slot_alloc as usize)
            + 2 * (self.lfs_ref_slot_alloc as usize)
            + (self.lfs_result_bytes as usize)
            + 2 * (self.colocated_slot_bytes as usize)
            + (self.src_neighbor_info_bytes as usize)
            + (self.src_neighbor_pixel_bytes as usize)
            + (self.src_neighbor_data_bytes as usize)
            + 8 * (self.ec_slot_alloc as usize)
    }

    /// Total 16 KiB-aligned backing bytes across all 11 buffer groups (including the 3 `CodedData`
    /// and 3 `CodedHeader` slots).
    pub const fn total_pool_bytes(&self) -> usize {
        self.internal_pool_bytes()
            + 3 * (self.coded_data_slot_bytes as usize)
            + 3 * (self.coded_hdr_slot_bytes as usize)
    }
}

/// Complete working-buffer set for `Start_AVC` (`cmd = 6`, `0x3180` B) verified against live
/// `t8132` H.264 encode telemetry (`§9.3`, `§9.14`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveStartAvcBuffers {
    pub state_iova: u64,
    pub state_len: u32,
    pub recon_y_iovas: [u64; 2],
    pub recon_meta_iovas: [u64; 2],
    pub aux20800_iovas: [u64; 2],
    pub pool14000_iova: u64,
    pub me_pool_iovas: [u64; 3],
    pub aux_pool_iovas: [u64; 3],
    pub pool20000_iovas: [u64; 2],
    pub qp_map_iova: u64,
    /// Optional 2nd `SNI` (`+0x1360`) slot required by `t8132` HEVC (`§9.16.2`); `0` for H.264.
    pub sni_aux_iova: u64,
    pub thumb_iova: u64,
    /// Optional 2nd `SNP` (`+0x13a0`) slot required by `t8132` HEVC (`§9.16.2`); `0` for H.264.
    pub snp_aux_iova: u64,
    pub meta_iova: u64,
    /// Optional 2nd `SND` (`+0x13e0`) slot required by `t8132` HEVC (`§9.16.2`); `0` for H.264.
    pub snd_aux_iova: u64,
    /// `saSrcNeighborFwData[0..1]` (`+0x2540/+0x2550`) slots required by `t8132` HEVC (`§9.16.2`);
    /// `[0, 0]` for H.264.
    pub sn_fw_data_iovas: [u64; 2],
    /// 8 internal entropy-coding scratch pairs (`ec_data` + `ec_hdr`).
    pub out_ring_iovas: [u64; 8],
    pub out_hdr_iovas: [u64; 8],
}

impl AveStartAvcBuffers {
    /// Carves every internal `Start_AVC` buffer out of a contiguous IOVA pool starting at
    /// `pool_base_iova` according to `layout`, attaching the caller's 3 bitstream (`coded_data_iovas`)
    /// and 3 header (`coded_hdr_iovas`) slots. Returns `(buffers, bytes_used)`.
    pub fn carve_from_pool(
        layout: &AveStartAvcLayout,
        pool_base_iova: u64,
        coded_data_iovas: [u64; 3],
        coded_hdr_iovas: [u64; 3],
    ) -> (Self, usize) {
        let mut cur = pool_base_iova;
        let mut take = |bytes: u32| -> u64 {
            let at = cur;
            cur += u64::from((bytes + 0x3fff) & !0x3fff);
            at
        };
        let state_iova = take(layout.state_bytes);
        let mut recon_meta_iovas = [0u64; 2];
        let mut recon_y_iovas = [0u64; 2];
        for i in 0..2 {
            let base = take(layout.recon_slot_alloc);
            recon_meta_iovas[i] = base;
            recon_y_iovas[i] = base + u64::from(layout.recon_y_data_off);
        }
        let aux20800_iovas = [take(layout.lfs_ref_slot_alloc), take(layout.lfs_ref_slot_alloc)];
        let pool14000_iova = take(layout.lfs_result_bytes);
        let pool20000_iovas = [take(layout.colocated_slot_bytes), take(layout.colocated_slot_bytes)];
        let qp_map_iova = take(layout.src_neighbor_info_bytes);
        let thumb_iova = take(layout.src_neighbor_pixel_bytes);
        let meta_iova = take(layout.src_neighbor_data_bytes);
        let mut out_ring_iovas = [0u64; 8];
        let mut out_hdr_iovas = [0u64; 8];
        for i in 0..8 {
            let base = take(layout.ec_slot_alloc);
            out_ring_iovas[i] = base;
            out_hdr_iovas[i] = base + u64::from(layout.ec_data_bytes);
        }
        let used = (cur - pool_base_iova) as usize;
        (
            Self {
                state_iova,
                state_len: layout.state_bytes,
                recon_y_iovas,
                recon_meta_iovas,
                aux20800_iovas,
                pool14000_iova,
                me_pool_iovas: coded_data_iovas,
                aux_pool_iovas: coded_hdr_iovas,
                pool20000_iovas,
                qp_map_iova,
                sni_aux_iova: 0,
                thumb_iova,
                snp_aux_iova: 0,
                meta_iova,
                snd_aux_iova: 0,
                sn_fw_data_iovas: [0; 2],
                out_ring_iovas,
                out_hdr_iovas,
            },
            used,
        )
    }
}

/// Writes one `Start_AVC` (`cmd = 6`, `0x3180` B) command at `ring + base` with zero allocation (`§9.3`, `§9.6`, `§9.14`).
pub fn write_ave_start_avc(
    ring: &impl DmaMem,
    base: usize,
    cfg: &AveSessionConfig,
    bufs: &AveStartAvcBuffers,
    cookie: u64,
    session_handle: u64,
) -> Result<(), AveError> {
    cfg.validate()?;
    if base + AVE_CMD_START_AVC_BYTES as usize > ring.len() {
        return Err(AveError::InvalidSurface);
    }
    zero_dma(ring, base, AVE_CMD_START_AVC_BYTES as usize);
    write_ave_cmd_header(ring, base, AVE_CMD_START_AVC, u32::from(AVE_CMD_START_AVC), cookie, session_handle, cfg.codec, 0x36)?;

    let layout = AveStartAvcLayout::for_resolution(cfg.width, cfg.height);
    let aligned_w = layout.aligned_w;
    let aligned_h = layout.aligned_h;
    let (bitrate_bps, qp) = match cfg.rate_control {
        AveRateControl::Cbr { kbps } => (kbps.saturating_mul(1000), 26u32),
        AveRateControl::Vbr { target_kbps, .. } => (target_kbps.saturating_mul(1000), 26u32),
        AveRateControl::ConstantQp { qp } => (0u32, u32::from(qp)),
    };
    let fps = (cfg.fps_num / cfg.fps_den.max(1)).max(1);
    let (level_enum, _) = ave_h264_level(cfg.width, cfg.height, fps);
    let crop_right = aligned_w.saturating_sub(cfg.width) / 2;
    let crop_bottom = aligned_h.saturating_sub(cfg.height) / 2;
    let has_crop = u32::from(crop_right != 0 || crop_bottom != 0);

    write_u64_le(ring, base + 0x0048, bufs.state_iova);
    ring.w32(base + 0x0050, bufs.state_len);
    ring.w32(base + 0x007c, 1);
    ring.w32(base + 0x0094, 0x36);
    for off in [0x00c0usize, 0x00c4, 0x00c8, 0x00cc, 0x00d0] {
        ring.w32(base + off, 1);
    }

    ring.w32(base + 0x0214, 0x39d);
    ring.w32(base + 0x0218, AVE_CHIP_ID_T8132);
    ring.w32(base + 0x0220, fps);
    ring.w32(base + 0x0234, 1);
    ring.w32(base + 0x0238, bitrate_bps);
    ring.w32(base + 0x0240, qp);
    ring.w32(base + 0x0244, qp);
    ring.w32(base + 0x0248, qp);
    ring.w32(base + 0x028c, 0x3ff0_0000);
    ring.w32(base + 0x0294, 0x3fe0_0000);
    ring.w32(base + 0x029c, 0x30);
    ring.w32(base + 0x02a0, 0x200);
    ring.w32(base + 0x02ac, 1);
    ring.w32(base + 0x02b4, 1);
    ring.w32(base + 0x02b8, fps);
    ring.w32(base + 0x02c4, 0xbff0_0000);
    ring.w32(base + 0x02cc, 0xbff0_0000);
    ring.w32(base + 0x02d0, 1);
    ring.w32(base + 0x02e4, 1);
    ring.w32(base + 0x02f4, 1);
    ring.w32(base + 0x02f8, 1);
    ring.w32(base + 0x02fc, cfg.max_lookahead);
    ring.w32(base + 0x0300, 0x202);
    ring.w32(base + 0x030c, 0x30);
    ring.w32(base + 0x0310, fps);
    ring.w32(base + 0x0320, 1);
    ring.w32(base + 0x0338, 0xffff_ffff);
    ring.w32(base + 0x033c, 0xffff_ffff);

    ring.w32(base + 0x0368, aligned_w);
    ring.w32(base + 0x036c, aligned_h);
    ring.w32(base + 0x0370, 2);
    ring.w32(base + 0x0384, 0x20);

    for i in 0..2 {
        let off = base + 0x0390 + i * 0x20;
        write_u64_le(ring, off, bufs.recon_y_iovas[i]);
        ring.w32(off + 0x08, layout.recon_y_data_bytes);
        write_u64_le(ring, off + 0x10, bufs.recon_meta_iovas[i]);
        ring.w32(off + 0x18, layout.recon_y_hdr_bytes);
    }
    for i in 0..2 {
        let off = base + 0x07d0 + i * 0x20;
        write_u64_le(ring, off, bufs.aux20800_iovas[i]);
        ring.w32(off + 0x08, layout.lfs_ref_field_bytes);
        write_u64_le(ring, off + 0x10, bufs.aux20800_iovas[i]);
    }
    write_u64_le(ring, base + 0x0c10, bufs.pool14000_iova);
    ring.w32(base + 0x0c18, layout.lfs_result_bytes);
    for i in 0..3 {
        write_u64_le(ring, base + 0x0d50 + i * 0x10, bufs.me_pool_iovas[i]);
        ring.w32(base + 0x0d58 + i * 0x10, layout.coded_data_slot_bytes);
        write_u64_le(ring, base + 0x0f50 + i * 0x10, bufs.aux_pool_iovas[i]);
        ring.w32(base + 0x0f58 + i * 0x10, layout.coded_hdr_slot_bytes);
    }
    for i in 0..2 {
        write_u64_le(ring, base + 0x1130 + i * 0x10, bufs.pool20000_iovas[i]);
        ring.w32(base + 0x1138 + i * 0x10, layout.colocated_slot_bytes);
    }
    write_u64_le(ring, base + 0x1350, bufs.qp_map_iova);
    ring.w32(base + 0x1358, layout.src_neighbor_info_bytes);
    write_u64_le(ring, base + 0x1390, bufs.thumb_iova);
    ring.w32(base + 0x1398, layout.src_neighbor_pixel_bytes);
    write_u64_le(ring, base + 0x13d0, bufs.meta_iova);
    ring.w32(base + 0x13d8, layout.src_neighbor_data_bytes);

    // 4 groups x 2 entropy-coding descriptor pairs (`+0x1410, +0x1490, +0x1510, +0x1590`).
    for g in 0..4 {
        let gbase = base + 0x1410 + g * 0x80;
        for p in 0..2 {
            let idx = g * 2 + p;
            let poff = gbase + p * 0x20;
            write_u64_le(ring, poff, bufs.out_ring_iovas[idx]);
            ring.w32(poff + 0x08, layout.ec_data_bytes);
            write_u64_le(ring, poff + 0x10, bufs.out_hdr_iovas[idx]);
            ring.w32(poff + 0x18, layout.ec_hdr_bytes);
        }
    }

    // H.264 SPS/PPS/encoder configuration block (`+0x2580..+0x2fd8`, `§9.14.2`).
    ring.w32(base + 0x2580, 0x0100_0000);
    ring.w32(base + 0x2588, 2);
    ring.w32(base + 0x258c, 3);
    ring.w32(base + 0x2594, 1);
    ring.w32(base + 0x2598, 8);
    ring.w32(base + 0x25a4, 0x100);
    ring.w32(base + 0x25cc, 1);
    ring.w32(base + 0x25d4, 1);
    ring.w32(base + 0x25dc, aligned_h);
    ring.w32(base + 0x26dc, 4);
    ring.w32(base + 0x26f8, 21);
    ring.w32(base + 0x2704, 1);
    ring.w32(base + 0x2708, 1);
    ring.w32(base + 0x2734, 1);
    ring.w32(base + 0x2738, 16);
    ring.w32(base + 0x27c0, 8);
    ring.w32(base + 0x291c, 6);
    ring.w32(base + 0x2938, level_enum);
    ring.w32(base + 0x2940, 1);
    ring.w32(base + 0x2970, 0x0010_0000);
    for off in (0x2974..0x2d30).step_by(4) {
        ring.w32(base + off, 0x0010_0010);
    }
    ring.w32(base + 0x2d30, 0x0000_0010);
    ring.w32(base + 0x2d34, 1);
    ring.w32(base + 0x2d3c, 2);
    ring.w32(base + 0x2d44, 1);
    ring.w32(base + 0x2d4c, (aligned_w / 16).saturating_sub(1));
    ring.w32(base + 0x2d50, (aligned_h / 16).saturating_sub(1));
    ring.w32(base + 0x2d54, 1);
    ring.w32(base + 0x2d58, 1);
    ring.w32(base + 0x2d5c, 0x0100_0000);
    ring.w32(base + 0x2d60, 5);
    ring.w32(base + 0x2d68, 1);
    ring.w32(base + 0x2d6c, 2);
    ring.w32(base + 0x2d70, 2);
    ring.w32(base + 0x2d74, 2);
    ring.w32(base + 0x2db4, has_crop);
    ring.w32(base + 0x2dbc, crop_right);
    ring.w32(base + 0x2dc4, crop_bottom);
    ring.w32(base + 0x2dc8, 1);
    // H.264 PPS block (`+0x2fd0..+0x315f`, `§9.8.1`, `§9.13`, `§9.15.3`): CABAC/CAVLC, QP offsets (`-13`),
    // deblocking control, 8x8 transform, active flag, and encoder-pipe tail enables.
    ring.w32(base + 0x2fd8, u32::from(cfg.cabac));
    for off in (0x3004..=0x301c).step_by(4) {
        ring.w32(base + off, 0xffff_fff3);
    }
    ring.w32(base + 0x3020, 0x0100_0001);
    for off in (0x302c..=0x3044).step_by(4) {
        ring.w32(base + off, 0xffff_fff3);
    }
    ring.w32(base + 0x3048, 1);
    ring.w32(base + 0x3150, 1);
    ring.w32(base + 0x3158, 1);
    // Header tail tag observed in live `t8132` `Start_AVC` capture.
    ring.w32(base + 0x002c, 0x1e0);
    Ok(())
}

/// Zero-allocation MSB-first ITU-T H.264 Exp-Golomb bit writer (`#![no_std]`).
struct H264BitWriter<'a> {
    dst: &'a mut [u8],
    bit_pos: usize,
}

impl<'a> H264BitWriter<'a> {
    fn new(dst: &'a mut [u8]) -> Self {
        dst.fill(0);
        Self { dst, bit_pos: 0 }
    }

    fn write_bit(&mut self, bit: u32) {
        let byte = self.bit_pos >> 3;
        if byte < self.dst.len() {
            if (bit & 1) != 0 {
                self.dst[byte] |= 1u8 << (7 - (self.bit_pos & 7));
            }
            self.bit_pos += 1;
        }
    }

    fn write_bits(&mut self, val: u32, count: u32) {
        for i in (0..count).rev() {
            self.write_bit((val >> i) & 1);
        }
    }

    fn write_ue(&mut self, val: u32) {
        let code = u64::from(val) + 1;
        let bits = 64 - code.leading_zeros();
        for _ in 0..(bits - 1) {
            self.write_bit(0);
        }
        for i in (0..bits).rev() {
            self.write_bit(((code >> i) & 1) as u32);
        }
    }

    fn write_se(&mut self, val: i32) {
        let mapped = if val <= 0 {
            ((-val) as u32).saturating_mul(2)
        } else {
            (val as u32).saturating_mul(2).saturating_sub(1)
        };
        self.write_ue(mapped);
    }

    fn write_rbsp_trailing(&mut self) -> usize {
        self.write_bit(1);
        while (self.bit_pos & 7) != 0 {
            self.write_bit(0);
        }
        self.bit_pos >> 3
    }
}

fn append_annexb_nalu(nal_header: u8, rbsp: &[u8], out: &mut [u8], pos: &mut usize) -> bool {
    if *pos + 5 > out.len() {
        return false;
    }
    out[*pos..*pos + 4].copy_from_slice(&[0, 0, 0, 1]);
    out[*pos + 4] = nal_header;
    *pos += 5;
    let mut zeros = 0u32;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            if *pos >= out.len() {
                return false;
            }
            out[*pos] = 0x03;
            *pos += 1;
            zeros = 0;
        }
        if *pos >= out.len() {
            return false;
        }
        out[*pos] = b;
        *pos += 1;
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    true
}

/// Serializes the raw MSB-first H.264 slice-header suffix bits for `Process_AVC + 0x0ebc`
/// starting at `ue(v) slice_type` (no start code, no NAL header, no `first_mb_in_slice`, no EPB;
/// `§9.8.2`). Returns the exact bit length written.
pub fn write_ave_slice_header_suffix(
    is_idr: bool,
    frame_num: u32,
    idr_pic_id: u32,
    poc_lsb: u32,
    cabac: bool,
    qp_delta: i32,
    dst: &mut [u8],
) -> u32 {
    let mut bw = H264BitWriter::new(dst);
    // slice_type: 2 = I-slice (IDR), 0 = P-slice.
    bw.write_ue(if is_idr { 2 } else { 0 });
    // pic_parameter_set_id = 0.
    bw.write_ue(0);
    // frame_num: u(log2_max_frame_num_minus4 + 4) = u(5) (`log2_max_frame_num_minus4 = 1`).
    bw.write_bits(frame_num & 0x1f, 5);
    if is_idr {
        bw.write_ue(idr_pic_id);
    }
    // pic_order_cnt_lsb: u(log2_max_pic_order_cnt_lsb_minus4 + 4) = u(6) (`minus4 = 2`).
    bw.write_bits(poc_lsb & 0x3f, 6);
    if !is_idr {
        // num_ref_idx_active_override_flag = 0.
        bw.write_bit(0);
        // ref_pic_list_modification_flag_l0 = 0.
        bw.write_bit(0);
    }
    // dec_ref_pic_marking:
    if is_idr {
        // no_output_of_prior_pics_flag = 0, long_term_reference_flag = 0.
        bw.write_bit(0);
        bw.write_bit(0);
    } else {
        // adaptive_ref_pic_marking_mode_flag = 0.
        bw.write_bit(0);
    }
    if !is_idr && cabac {
        // cabac_init_idc = 0.
        bw.write_ue(0);
    }
    bw.write_se(qp_delta);
    // disable_deblocking_filter_idc = 0 (enabled), slice_alpha_c0_offset_div2 = 0, beta = 0.
    bw.write_ue(0);
    bw.write_se(0);
    bw.write_se(0);
    bw.bit_pos as u32
}

/// Generates standalone Annex-B H.264 High-profile SPS (`0x67`) + PPS (`0x68`) NALUs matching
/// [`write_ave_start_avc`] at the default level (`4.0`, or auto-selected via
/// [`write_ave_h264_sps_pps_annexb_for_fps`]) (`§9.8.3`, `§9.14.2`).
pub fn write_ave_h264_sps_pps_annexb(width: u32, height: u32, cabac: bool, dst: &mut [u8]) -> usize {
    let (_, level_idc) = ave_h264_level(width, height, 60);
    write_ave_h264_sps_pps_annexb_with_level(width, height, level_idc.max(40), cabac, dst)
}

/// Generates standalone Annex-B H.264 High-profile SPS (`0x67`) + PPS (`0x68`) NALUs with exact
/// `level_idc` matching [`ave_h264_level`] for `(width, height, fps)` (`§9.14.2`).
pub fn write_ave_h264_sps_pps_annexb_for_fps(width: u32, height: u32, fps: u32, cabac: bool, dst: &mut [u8]) -> usize {
    let (_, level_idc) = ave_h264_level(width, height, fps);
    write_ave_h264_sps_pps_annexb_with_level(width, height, level_idc, cabac, dst)
}

fn write_ave_h264_sps_pps_annexb_with_level(
    width: u32,
    height: u32,
    level_idc: u32,
    cabac: bool,
    dst: &mut [u8],
) -> usize {
    let aligned_w = width.next_multiple_of(16);
    let aligned_h = height.next_multiple_of(16);
    let crop_right = (aligned_w.saturating_sub(width)) / 2;
    let crop_bottom = (aligned_h.saturating_sub(height)) / 2;
    let has_crop = crop_right != 0 || crop_bottom != 0;

    let mut sps_rbsp = [0u8; 64];
    let sps_len = {
        let mut bw = H264BitWriter::new(&mut sps_rbsp);
        bw.write_bits(100, 8);       // profile_idc = High (100)
        bw.write_bits(0, 8);         // constraint_set_flags = 0
        bw.write_bits(level_idc, 8); // level_idc (e.g. 30=L3.0, 42=L4.2, 51=L5.1 for 1080p120)
        bw.write_ue(0);        // seq_parameter_set_id = 0
        bw.write_ue(1);        // chroma_format_idc = 1 (4:2:0)
        bw.write_ue(0);        // bit_depth_luma_minus8 = 0
        bw.write_ue(0);        // bit_depth_chroma_minus8 = 0
        bw.write_bit(0);       // qpprime_y_zero_transform_bypass_flag = 0
        bw.write_bit(0);       // seq_scaling_matrix_present_flag = 0
        bw.write_ue(1);        // log2_max_frame_num_minus4 = 1 -> 5-bit frame_num
        bw.write_ue(0);        // pic_order_cnt_type = 0
        bw.write_ue(2);        // log2_max_pic_order_cnt_lsb_minus4 = 2 -> 6-bit poc_lsb
        bw.write_ue(1);        // max_num_ref_frames = 1 (matches Start_AVC +0x2d44)
        bw.write_bit(0);       // gaps_in_frame_num_value_allowed_flag = 0
        bw.write_ue((aligned_w / 16).saturating_sub(1));
        bw.write_ue((aligned_h / 16).saturating_sub(1));
        bw.write_bit(1);       // frame_mbs_only_flag = 1
        bw.write_bit(1);       // direct_8x8_inference_flag = 1
        bw.write_bit(u32::from(has_crop));
        if has_crop {
            bw.write_ue(0);
            bw.write_ue(crop_right);
            bw.write_ue(0);
            bw.write_ue(crop_bottom);
        }
        bw.write_bit(0);       // vui_parameters_present_flag = 0
        bw.write_rbsp_trailing()
    };

    let mut pps_rbsp = [0u8; 32];
    let pps_len = {
        let mut bw = H264BitWriter::new(&mut pps_rbsp);
        bw.write_ue(0);                    // pic_parameter_set_id = 0
        bw.write_ue(0);                    // seq_parameter_set_id = 0
        bw.write_bit(u32::from(cabac));    // entropy_coding_mode_flag (1 = CABAC)
        bw.write_bit(0);                   // bottom_field_pic_order_in_frame_present_flag = 0
        bw.write_ue(0);                    // num_slice_groups_minus1 = 0
        bw.write_ue(0);                    // num_ref_idx_l0_default_active_minus1 = 0
        bw.write_ue(0);                    // num_ref_idx_l1_default_active_minus1 = 0
        bw.write_bit(0);                   // weighted_pred_flag = 0
        bw.write_bits(0, 2);               // weighted_bipred_idc = 0
        bw.write_se(0);                    // pic_init_qp_minus26 = 0
        bw.write_se(0);                    // pic_init_qs_minus26 = 0
        bw.write_se(0);                    // chroma_qp_index_offset = 0
        bw.write_bit(1);                   // deblocking_filter_control_present_flag = 1
        bw.write_bit(0);                   // constrained_intra_pred_flag = 0
        bw.write_bit(0);                   // redundant_pic_cnt_present_flag = 0
        bw.write_bit(1);                   // transform_8x8_mode_flag = 1
        bw.write_bit(0);                   // pic_scaling_matrix_present_flag = 0
        bw.write_se(0);                    // second_chroma_qp_index_offset = 0
        bw.write_rbsp_trailing()
    };

    let mut pos = 0usize;
    if !append_annexb_nalu(0x67, &sps_rbsp[..sps_len], dst, &mut pos) {
        return 0;
    }
    if !append_annexb_nalu(0x68, &pps_rbsp[..pps_len], dst, &mut pos) {
        return 0;
    }
    pos
}

/// RC feedback block size (`0x954` B) copied from previous frame's `pCodedHeader + 0xb150` into
/// `Process_AVC + 0x0048` (`§9.8.2`).
pub const AVE_RC_FEEDBACK_BYTES: usize = 0x0954;
pub const AVE_CODED_HEADER_RC_OFF: usize = 0xb150;

/// Writes one `Process_AVC` (`cmd = 8`, `0x63d8` B) H.264 encode frame job at `ring + base` with
/// zero heap allocation (`§9.6`, `§9.8.2`).
#[allow(clippy::too_many_arguments)]
pub fn write_ave_process_avc(
    ring: &impl DmaMem,
    base: usize,
    cfg: &AveSessionConfig,
    job: &AveEncodeJob,
    coded_hdr_iova: u64,
    frame_num: u32,
    frame_slot_idx: u32,
    prev_coded_hdr: Option<&impl DmaMem>,
    cookie: u64,
    session_handle: u64,
) -> Result<(), AveError> {
    cfg.validate()?;
    job.input.validate()?;
    if frame_slot_idx > 29
        || (job.input.y_stride & 0x3f) != 0
        || (job.input.uv_stride & 0x3f) != 0
        || job.bitstream_iova == 0
        || job.bitstream_capacity == 0
        || coded_hdr_iova == 0
        || base + AVE_CMD_PROCESS_AVC_BYTES as usize > ring.len()
    {
        return Err(AveError::InvalidSurface);
    }

    zero_dma(ring, base, AVE_CMD_PROCESS_AVC_BYTES as usize);
    write_ave_cmd_header(
        ring,
        base,
        AVE_CMD_PROCESS_AVC,
        0x15 + frame_slot_idx,
        cookie,
        session_handle,
        AveCodec::H264,
        0x36,
    )?;
    // Live `t8132` `Process_AVC` header (`§9.13`): `+0x24 = 0`, `+0x2c = 0x0140`, `+0x30 = 0x02c4_0200`.
    ring.w32(base + 0x24, 0);
    ring.w32(base + 0x2c, 0x0140);
    write_u64_le(ring, base + 0x30, 0x02c4_0200);

    // Block 0 (`+0x0048`, `0x954` B): copy previous frame's RC feedback if provided.
    if let Some(prev) = prev_coded_hdr {
        if prev.len() >= AVE_CODED_HEADER_RC_OFF + AVE_RC_FEEDBACK_BYTES {
            let mut chunk = [0u8; 64];
            let mut off = 0usize;
            while off < AVE_RC_FEEDBACK_BYTES {
                let n = (AVE_RC_FEEDBACK_BYTES - off).min(chunk.len());
                prev.read(AVE_CODED_HEADER_RC_OFF + off, &mut chunk[..n]);
                ring.write(base + 0x0048 + off, &chunk[..n]);
                off += n;
            }
        }
    }

    let fps = (cfg.fps_num / cfg.fps_den.max(1)).max(1);
    let bitrate_bps = match cfg.rate_control {
        AveRateControl::Cbr { kbps } => kbps.saturating_mul(1000),
        AveRateControl::Vbr { target_kbps, .. } => target_kbps.saturating_mul(1000),
        AveRateControl::ConstantQp { .. } => 1_500_000,
    };

    // Block 1 (`+0x099c..+0x12bf`, `§9.13`): enable firmware-native Annex-B H.264 slice header
    // generation (6 live-verified words; firmware synthesizes full slice header + start code).
    ring.w32(base + 0x099c, 1);
    ring.w32(base + 0x09a8, 2);
    ring.w32(base + 0x09bc, 1);
    ring.w32(base + 0x09d4, 1);
    ring.w32(base + 0x0eb4, 1);
    ring.w32(base + 0x12bc, 0xffff_ffff);

    // Block 2 SVERC rate-control parameters (`+0x1610..+0x29fc`, `§9.13`, `§9.15.3`).
    ring.w32(base + 0x1610, fps);
    ring.w32(base + 0x1620, bitrate_bps);
    ring.w32(base + 0x1680, cfg.throughput_mode as u32);
    ring.w32(base + 0x29fc, 0xffff_ffff);

    // Block 2 NV12 input surface (`+0x5830..+0x58ef`, `§9.13`): exact visible plane sizes & dims.
    let y_bytes = job.input.y_stride.saturating_mul(cfg.height);
    let uv_bytes = job.input.uv_stride.saturating_mul(cfg.height / 2);
    write_u64_le(ring, base + 0x5830, job.input.y_iova);
    ring.w32(base + 0x5838, y_bytes);
    ring.w32(base + 0x583c, job.input.y_stride);
    write_u64_le(ring, base + 0x5850, job.input.uv_iova);
    ring.w32(base + 0x5858, uv_bytes);
    ring.w32(base + 0x585c, job.input.uv_stride);
    ring.w32(base + 0x58e8, cfg.width);
    ring.w32(base + 0x58ec, cfg.height);

    // Block 2 pre-registered output slot (`Start_AVC +0x0d50[slot]` / `+0x0f50[slot]`) & timing (`§9.13`).
    ring.write(base + 0x61b0, &[0]);
    ring.w32(base + 0x61b4, frame_slot_idx);
    write_u64_le(ring, base + 0x61b8, job.bitstream_iova);
    write_u64_le(ring, base + 0x61c0, coded_hdr_iova);
    ring.w32(base + 0x61c8, job.bitstream_capacity);

    write_u64_le(ring, base + 0x6228, u64::from(frame_num));
    // Live `t8132` uses `5` for normal RC frame coding (`0` -> auto IDR, `1+` -> P) and `3` for forced mid-stream IDR.
    ring.w32(base + 0x6238, if job.force_idr && frame_num > 0 { 3 } else { 5 });
    write_u64_le(ring, base + 0x6268, (fps as f64).to_bits());
    // Convert `pts_100ns` (`10 MHz`) into `AVE_TIMESCALE_HZ` (`14.4 MHz`), falling back to `frame_num / fps`.
    let pts_ticks = if job.pts_100ns > 0 {
        ((job.pts_100ns as u128) * u128::from(AVE_TIMESCALE_HZ) / 10_000_000u128) as u64
    } else {
        u64::from(frame_num).saturating_mul(u64::from(AVE_TIMESCALE_HZ / fps))
    };
    write_u64_le(ring, base + 0x6270, pts_ticks);
    ring.w32(base + 0x6278, AVE_TIMESCALE_HZ);
    Ok(())
}

/// Encodes one H.264 / HEVC encode command slot at `ring_iova + 0x5000` (`§9.3`) with zero heap allocation.
pub fn write_ave_encode_cmd(
    ring: &impl DmaMem,
    cfg: &AveSessionConfig,
    bufs: &AveSessionBuffers,
    job: &AveEncodeJob,
) -> Result<(), AveError> {
    cfg.validate()?;
    job.input.validate()?;
    if ring.len() < AVE_RING_SLOT_STRIDE + 0x3000 {
        return Err(AveError::InvalidSurface);
    }
    let base = AVE_RING_SLOT_STRIDE;
    let aligned_w = cfg.width.next_multiple_of(16);
    let aligned_h = cfg.height.next_multiple_of(16);
    let (profile_tag, codec_id) = match cfg.codec {
        AveCodec::H264 => (0x0au32, 1u32),
        AveCodec::Hevc => (0x14u32, 2u32),
    };
    let (bitrate_bps, qp) = match cfg.rate_control {
        AveRateControl::Cbr { kbps } => (kbps.saturating_mul(1000), 26u32),
        AveRateControl::Vbr { target_kbps, .. } => (target_kbps.saturating_mul(1000), 26u32),
        AveRateControl::ConstantQp { qp } => (0u32, u32::from(qp)),
    };
    let fps = (cfg.fps_num / cfg.fps_den.max(1)).max(1);

    ring.w32(base + 0x0000, 6);
    ring.w32(base + 0x0008, 500);
    ring.w32(base + 0x0010, profile_tag);
    ring.w32(base + 0x0018, 1);
    ring.w32(base + 0x001c, codec_id);
    ring.w32(base + 0x0020, 6);
    write_u64_le(ring, base + 0x0048, bufs.state_iova);
    ring.w32(base + 0x0050, bufs.state_len);

    ring.w32(base + 0x0220, fps);
    ring.w32(base + 0x0234, 1);
    ring.w32(base + 0x0238, bitrate_bps);
    ring.w32(base + 0x0240, qp);
    ring.w32(base + 0x0244, qp);
    ring.w32(base + 0x0248, qp);
    ring.w32(base + 0x02b8, fps);
    ring.w32(base + 0x0310, fps);

    ring.w32(base + 0x0368, aligned_w);
    ring.w32(base + 0x036c, aligned_h);
    ring.w32(base + 0x0370, 2);

    // Reconstructed reference frame buffers (2 slots).
    for i in 0..2 {
        let off = base + 0x0390 + i * 0x20;
        write_u64_le(ring, off, bufs.recon_y_iovas[i]);
        ring.w32(off + 0x08, 0x3_c000);
        write_u64_le(ring, off + 0x10, bufs.recon_meta_iovas[i]);
        ring.w32(off + 0x18, 0x4000);
    }
    // ME/colocated pools & 48 KiB aux pools.
    for i in 0..3 {
        write_u64_le(ring, base + 0x0d50 + i * 0x10, bufs.me_pool_iovas[i]);
        ring.w32(base + 0x0d58 + i * 0x10, 0x7_4000);
        write_u64_le(ring, base + 0x0f50 + i * 0x10, bufs.aux_pool_iovas[i]);
        ring.w32(base + 0x0f58 + i * 0x10, 0xc000);
    }

    // Input NV12 surface, QP map, metadata, and output bitstream target.
    write_u64_le(ring, base + 0x1350, bufs.qp_map_iova);
    ring.w32(base + 0x1358, 0x4000);
    write_u64_le(ring, base + 0x1390, job.input.y_iova);
    ring.w32(base + 0x1398, job.input.y_stride.saturating_mul(aligned_h * 3 / 2));
    write_u64_le(ring, base + 0x13d0, bufs.meta_iova);
    ring.w32(base + 0x13d8, 0x4000);

    write_u64_le(ring, base + 0x1410, job.bitstream_iova);
    ring.w32(base + 0x1418, job.bitstream_capacity);
    write_u64_le(ring, base + 0x1420, bufs.hdr_out_iova);
    ring.w32(base + 0x1428, 0x180);

    // Flat-16 quantization scaling lists (`+0x7974..+0x7d30`) & macroblock dimensions (`+0x7d4c..+0x7d50`).
    for off in (0x2974..0x2d30).step_by(4) {
        ring.w32(base + off, 0x0010_0010);
    }
    ring.w32(base + 0x2d30, 0x0000_0010);
    ring.w32(base + 0x2d4c, (aligned_w / 16).saturating_sub(1));
    ring.w32(base + 0x2d50, (aligned_h / 16).saturating_sub(1));
    ring.w32(base + 0x2fd8, u32::from(job.force_idr));
    Ok(())
}

/// Rings the `AVE` command doorbell (`ave[2]+0x000c = 2`), drains any async firmware log events
/// (`bit 3`), and waits for command completion (`bit 1`, `§9.2` Stage 5).
pub fn submit_ave_doorbell_and_wait(
    mbox: &impl Mmio,
    clock: &impl Clock,
    timeout_ns: u64,
) -> Result<(), AveError> {
    mbox.w32(AVE_MBOX_DOORBELL, AVE_DB_CMD);
    let start = clock.now_ns();
    loop {
        let st = mbox.r32(AVE_MBOX_STATUS);
        if (st & AVE_DB_ASYNC_ACK) != 0 {
            mbox.w32(AVE_MBOX_STATUS, AVE_DB_ASYNC_ACK);
            mbox.w32(AVE_MBOX_DOORBELL, AVE_DB_ASYNC_ACK);
        }
        if (st & AVE_DB_CMD) != 0 {
            mbox.w32(AVE_MBOX_STATUS, AVE_DB_CMD);
            return Ok(());
        }
        if clock.now_ns().saturating_sub(start) >= timeout_ns {
            return Err(AveError::Timeout);
        }
        clock.wait(25_000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::{AvePixelFormat, AveSurface};
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::{Cell, RefCell};

    struct SimClock(Cell<u64>);
    impl Clock for SimClock {
        fn now_ns(&self) -> u64 { self.0.get() }
        fn wait(&self, ns: u64) { self.0.set(self.0.get() + ns); }
    }

    /// Mirrors `AppleDmaBuf`'s strict 8-byte alignment check on `r64`/`w64` to guarantee all
    /// unaligned fields (`+0x00dc`, `+0x4c`) use `write_u64_le`/`read_u64_le`.
    struct SimMem(RefCell<Vec<u8>>);
    impl DmaMem for SimMem {
        fn bus(&self) -> u64 { 0x100_0053_c000 }
        fn len(&self) -> usize { self.0.borrow().len() }
        fn read(&self, off: usize, dst: &mut [u8]) { dst.copy_from_slice(&self.0.borrow()[off..off + dst.len()]); }
        fn write(&self, off: usize, src: &[u8]) { self.0.borrow_mut()[off..off + src.len()].copy_from_slice(src); }
        fn r32(&self, off: usize) -> u32 {
            assert_eq!(off % 4, 0);
            let mut b = [0u8; 4];
            self.read(off, &mut b);
            u32::from_le_bytes(b)
        }
        fn w32(&self, off: usize, v: u32) {
            assert_eq!(off % 4, 0);
            self.write(off, &v.to_le_bytes());
        }
        fn r64(&self, off: usize) -> u64 {
            if off % 8 != 0 { return 0; }
            let mut b = [0u8; 8];
            self.read(off, &mut b);
            u64::from_le_bytes(b)
        }
        fn w64(&self, off: usize, v: u64) {
            if off % 8 != 0 { return; }
            self.write(off, &v.to_le_bytes());
        }
    }

    struct SimAveHw<'a> {
        stage: Cell<u32>,
        status: Cell<u32>,
        cpu_status: Cell<u32>,
        msg: RefCell<[u32; 4]>,
        clk0: Cell<u32>,
        clk1: Cell<u32>,
        ring: &'a SimMem,
        tx_ring_off: usize,
        rx_ring_off: usize,
        rx_cursor: Cell<usize>,
    }

    impl<'a> SimAveHw<'a> {
        fn new(ring: &'a SimMem) -> Self {
            Self {
                stage: Cell::new(0),
                status: Cell::new(0),
                cpu_status: Cell::new(0x6c),
                msg: RefCell::new([0; 4]),
                clk0: Cell::new(0x1_0000),
                clk1: Cell::new(0x4_1336),
                ring,
                tx_ring_off: 0x3_0000,
                rx_ring_off: 0x3_1000,
                rx_cursor: Cell::new(0),
            }
        }
    }

    impl Mmio for SimAveHw<'_> {
        fn r8(&self, off: u32) -> u8 { self.r32(off) as u8 }
        fn r16(&self, off: u32) -> u16 { self.r32(off) as u16 }
        fn r32(&self, off: u32) -> u32 {
            match off {
                AVE_FABRIC_CLK0 => self.clk0.get(),
                AVE_FABRIC_CLK1 => self.clk1.get(),
                AVE_CPU_STATUS => self.cpu_status.get(),
                AVE_MBOX_STATUS => self.status.get(),
                AVE_MBOX_MSG0 => self.msg.borrow()[0],
                AVE_MBOX_MSG1 => self.msg.borrow()[1],
                AVE_MBOX_MSG2 => self.msg.borrow()[2],
                AVE_MBOX_MSG3 => self.msg.borrow()[3],
                AVE_MBOX_READY => u32::from(self.stage.get() >= 3),
                _ => 0,
            }
        }
        fn r64(&self, _off: u32) -> u64 { 0 }
        fn w8(&self, _off: u32, _v: u8) {}
        fn w16(&self, _off: u32, _v: u16) {}
        fn w32(&self, off: u32, v: u32) {
            match off {
                AVE_FABRIC_CLK0 => self.clk0.set(v),
                AVE_FABRIC_CLK1 => self.clk1.set(v),
                AVE_CPU_CTRL if v == AVE_CPU_CTRL_RUN => {
                    self.stage.set(1);
                    *self.msg.borrow_mut() = [2, 0x1_f280, 0x100, 0xc_0000];
                    self.status.set(AVE_DB_BOOT);
                }
                AVE_MBOX_STATUS => self.status.set(self.status.get() & !v),
                AVE_MBOX_MSG0 => self.msg.borrow_mut()[0] = v,
                AVE_MBOX_MSG1 => self.msg.borrow_mut()[1] = v,
                AVE_MBOX_MSG2 => self.msg.borrow_mut()[2] = v,
                AVE_MBOX_MSG3 => {
                    if v == AVE_BOOT_MAGIC && self.stage.get() == 3 {
                        self.msg.borrow_mut()[3] = 0;
                    } else {
                        self.msg.borrow_mut()[3] = v;
                    }
                }
                AVE_MBOX_DOORBELL if v == AVE_DB_BOOT => {
                    let s = self.stage.get() + 1;
                    self.stage.set(s);
                    if s == 2 {
                        *self.msg.borrow_mut() = [0x8002_4000, 0xffff_ffff, 0, 0];
                        self.status.set(AVE_DB_BOOT);
                    } else if s == 3 {
                        // Validate Stage-4b 44-byte boot-init struct at ring + 0x00c0.
                        let boot_base = 0xffff_ffff_8002_4000u64;
                        assert_eq!(read_u64_le(self.ring, AVE_RING_BOOT_STRUCT_OFF + 0x08), boot_base + 0x28000);
                        assert_eq!(read_u64_le(self.ring, AVE_RING_BOOT_STRUCT_OFF + 0x10), boot_base + 0x14000);
                        assert_eq!(self.ring.r32(AVE_RING_BOOT_STRUCT_OFF + 0x18), 0x1_0000);
                        assert_eq!(read_u64_le(self.ring, AVE_RING_BOOT_STRUCT_OFF + 0x1c), 0x100_01d3_4000);
                        assert_eq!(self.ring.r32(AVE_RING_BOOT_STRUCT_OFF + 0x24), 0xc_0000);
                        assert_eq!(self.ring.r32(AVE_RING_BOOT_STRUCT_OFF + 0x28), AVE_CHIP_ID_T8132);
                        // Populate `"IO"` (TX, bit 1) and `"IO_T2H"` (RX, bit 3) descriptors at +0x28000.
                        self.ring.write(AVE_RING_IPC_CH_OFF, b"IO\0");
                        self.ring.w32(AVE_RING_IPC_CH_OFF + 0x40, 0);
                        self.ring.w32(AVE_RING_IPC_CH_OFF + 0x44, 1);
                        self.ring.w32(AVE_RING_IPC_CH_OFF + 0x48, 8);
                        write_u64_le(self.ring, AVE_RING_IPC_CH_OFF + 0x4c, boot_base + self.tx_ring_off as u64);

                        let ch1 = AVE_RING_IPC_CH_OFF + 0x100;
                        self.ring.write(ch1, b"IO_T2H\0");
                        self.ring.w32(ch1 + 0x40, 1);
                        self.ring.w32(ch1 + 0x44, 3);
                        self.ring.w32(ch1 + 0x48, 8);
                        write_u64_le(self.ring, ch1 + 0x4c, boot_base + self.rx_ring_off as u64);
                        for i in 0..8 {
                            write_u64_le(self.ring, self.rx_ring_off + i * 0x40, 1);
                        }

                        *self.msg.borrow_mut() = [0x8004_c000, 0xffff_ffff, 0x12_c000, 0];
                        self.status.set(AVE_DB_BOOT);
                    }
                }
                AVE_MBOX_DOORBELL if v == AVE_DB_CMD => {
                    if self.msg.borrow()[0] == 0 {
                        self.msg.borrow_mut()[0] = AVE_BOOT_MAGIC;
                        self.cpu_status.set(AVE_CPU_STATUS_HALTED);
                        return;
                    }
                    // Consume any host-submitted TX slot (bit 0 == 0) and echo completion on RX.
                    let boot_base = 0xffff_ffff_8002_4000u64;
                    for i in 0..8 {
                        let tx_off = self.tx_ring_off + i * 0x40;
                        let w0 = read_u64_le(self.ring, tx_off);
                        if (w0 & 1) == 0 && w0 >= boot_base {
                            let sz = read_u64_le(self.ring, tx_off + 0x08);
                            let cmd_off = (w0 - boot_base) as usize;
                            self.ring.w32(cmd_off + 0x40, 0); // status = OK
                            write_u64_le(self.ring, tx_off, w0 | 1);
                            let ridx = self.rx_cursor.get();
                            let rx_off = self.rx_ring_off + ridx * 0x40;
                            write_u64_le(self.ring, rx_off + 0x08, sz);
                            write_u64_le(self.ring, rx_off + 0x10, 0);
                            write_u64_le(self.ring, rx_off, w0);
                            self.rx_cursor.set((ridx + 1) % 8);
                            self.status.set(self.status.get() | AVE_DB_CMD | AVE_DB_ASYNC_ACK);
                        }
                    }
                }
                AVE_MBOX_DOORBELL if v == AVE_DB_ASYNC_ACK => {
                    // Once the host returns the slot the firmware can immediately reuse its reply.
                    let last = (self.rx_cursor.get() + 7) % 8;
                    let reply = self.ring.r64(self.rx_ring_off + last * 0x40) & !3;
                    let base = 0xffff_ffff_8002_4000;
                    if reply >= base { self.ring.w32((reply - base) as usize + 0x40, u32::MAX); }
                }
                _ => {}
            }
        }
        fn w64(&self, _off: u32, _v: u64) {}
    }

    #[test]
    fn stage1_config_refuses_a_chip_without_a_device_id() {
        let mem = SimMem(RefCell::new(vec![0xa5u8; 0x2_8000]));
        for chip in [0, 0x8103, 0x8122, 0x8140, 0x8142, 0x6050, 0x8152, 0x9999] {
            let cfg = AveStage1Config::for_chip(chip, 0);
            assert_eq!(init_ave_stage1_config(&cfg, &mem, 0, &mem, 0x2_4000), Err(AveError::MissingHardware), "{chip:x}");
        }
        assert!(mem.0.borrow().iter().all(|&b| b == 0xa5), "a refused chip writes nothing");
        assert_eq!([0x8132, 0x6040, 0x6041].map(|c| AveStage1Config::for_chip(c, 0).dev_id), [Some(0x1a), Some(0x1b), Some(0x1c)]);
    }

    #[test]
    fn ave_t8132_boot_ipc_ring_and_coded_header_match_live_spec() {
        let log_mem = SimMem(RefCell::new(vec![0u8; 0x2_8000]));
        let s1 = AveStage1Config::for_chip(0x8132, 0xffff_ffff);
        init_ave_stage1_config(&s1, &log_mem, 0x100_0027_8000, &log_mem, 0x2_4000).unwrap();
        assert_eq!(log_mem.r32(0), AVE_FW_LOG_BYTES);
        assert_eq!(log_mem.r32(0x2_4004), AVE_STAGE1_DEV_ID_T8132);
        assert_eq!(log_mem.r32(0x2_4008), 1);
        assert_eq!(log_mem.r32(0x2_400c), 1);
        assert_eq!(read_u64_le(&log_mem, 0x2_4010), 1);
        assert_eq!(read_u64_le(&log_mem, 0x2_4020), 0x100_0027_8000);
        assert_eq!(log_mem.r32(0x2_4028), AVE_FW_LOG_BYTES);
        assert_eq!(log_mem.r32(0x2_4030), 0xffff_ffff);

        let ring = SimMem(RefCell::new(vec![0u8; 0x0024_0000]));
        let hw = SimAveHw::new(&ring);
        let clk = SimClock(Cell::new(0));
        let boot = boot_ave_firmware(
            &hw,
            &hw,
            &hw,
            &ring,
            0x100_0053_c000,
            0x100_01d3_4000,
            AVE_FW_HEAP_DEFAULT_BYTES,
            AVE_CHIP_ID_T8132,
            &clk,
            1_000_000_000,
        )
        .unwrap();
        assert_eq!(boot.num_channels, 2);
        assert_eq!(boot.fw_info_off, 0x1_f280);
        assert_eq!(boot.ch_entry_size, 0x100);
        assert_eq!(boot.scratch_bytes, 0xc_0000);
        assert_eq!(boot.boot_fw_va_base, 0xffff_ffff_8002_4000);
        assert_eq!(boot.ipc_ch_buf_fw_va, 0xffff_ffff_8004_c000);

        let mut ipc = AveIpcEngine::from_boot(&ring, &boot).unwrap();
        assert_eq!(ipc.tx.name_bytes(), b"IO");
        assert_eq!(ipc.tx.doorbell_bit, 1);
        assert_eq!(ipc.rx.name_bytes(), b"IO_T2H");
        assert_eq!(ipc.rx.doorbell_bit, 3);
        let cmd_off = ipc.safe_cmd_base_off();
        assert!(cmd_off >= 0x20_0000);

        // Submit Config(1) (`0x78` B) then Open(3) over 64-byte ownership-bit ring and verify OK.
        write_ave_config_cmd(&ring, 0x0140, 0x06a8_3859, AVE_MCC_DSID_T8132).unwrap();
        assert_eq!(ring.r32(0x0140), 1);
        assert_eq!(ring.r32(0x0160), 0xffff_ffff);
        assert_eq!(read_u64_le(&ring, 0x0170), 0x002d_c6c0);
        assert_eq!(ring.r32(0x0188), 0x0001_0100);
        assert_eq!(ring.r32(0x01a0), AVE_MCC_DSID_T8132);
        let (_, st_cfg) = ipc.submit_and_wait(&ring, &hw, 0x0140, AVE_CMD_CONFIG_BYTES, &clk, 1_000_000_000).unwrap();
        assert_eq!(st_cfg, 0);
        // Verify returning the `"IO_T2H"` RX slot preserved the firmware reply buffer VA (`fw_va | 1`).
        assert_eq!(ring.r64(ipc.rx.ring_off), (boot.boot_fw_va_base + 0x0140) | 1);

        write_ave_cmd_header(&ring, cmd_off, AVE_CMD_OPEN, u32::from(AVE_CMD_OPEN), 0x1f4, 0x0a, AveCodec::H264, 0x36).unwrap();
        let (rx, status) = ipc.submit_and_wait(&ring, &hw, cmd_off, AVE_CMD_HEADER_BYTES, &clk, 1_000_000_000).unwrap();
        assert_eq!(status, 0);
        assert_eq!(rx.ring_off, cmd_off);
        assert_eq!(rx.size, AVE_CMD_HEADER_BYTES);

        // Build full Start_AVC (`cmd = 6`) and verify critical fields.
        let cfg = AveSessionConfig::desklink_h264(640, 360, 30, 1500);
        let start_bufs = AveStartAvcBuffers {
            state_iova: 0x100_01bf_4000,
            state_len: 0x13_c000,
            recon_y_iovas: [0x100_002a_5000, 0x100_0030_9000],
            recon_meta_iovas: [0x100_002a_0000, 0x100_0030_4000],
            aux20800_iovas: [0x100_0056_0000, 0x100_0198_c000],
            pool14000_iova: 0x100_0050_0000,
            me_pool_iovas: [0x100_0036_8000, 0x100_003e_0000, 0x100_0045_8000],
            aux_pool_iovas: [0x100_004d_0000, 0x100_004e_0000, 0x100_004f_0000],
            pool20000_iovas: [0x100_0051_8000, 0x100_0053_c000],
            qp_map_iova: 0x100_019b_4000,
            sni_aux_iova: 0,
            thumb_iova: 0x100_019b_c000,
            snp_aux_iova: 0,
            meta_iova: 0x100_019c_c000,
            snd_aux_iova: 0,
            sn_fw_data_iovas: [0; 2],
            out_ring_iovas: [0x100_019d_4000; 8],
            out_hdr_iovas: [0x100_01a1_0000; 8],
        };
        write_ave_start_avc(&ring, cmd_off, &cfg, &start_bufs, 2, 0x0a).unwrap();
        assert_eq!(ring.r32(cmd_off), 6);
        assert_eq!(ring.r32(cmd_off + 0x238), 1_500_000);
        assert_eq!(ring.r32(cmd_off + 0x368), 640);
        assert_eq!(ring.r32(cmd_off + 0x36c), 368);
        assert_eq!(ring.r32(cmd_off + 0x2d4c), 39);
        assert_eq!(ring.r32(cmd_off + 0x2d50), 22);
        let (_, st6) = ipc.submit_and_wait(&ring, &hw, cmd_off, AVE_CMD_START_AVC_BYTES, &clk, 1_000_000_000).unwrap();
        assert_eq!(st6, 0);
        let mut pps_tail = [0u8; 4];
        ring.read(cmd_off + 0x3020, &mut pps_tail);
        assert_eq!((pps_tail[0], pps_tail[3]), (1, 1), "deblocking + transform_8x8 flags");
        let mut pps_active = [0u8; 1];
        ring.read(cmd_off + 0x3048, &mut pps_active);
        assert_eq!(pps_active[0], 1, "PPS active flag");

        // Verify Annex-B SPS + PPS generation.
        let mut sps_pps = [0u8; 64];
        let sps_pps_len = write_ave_h264_sps_pps_annexb(640, 360, true, &mut sps_pps);
        assert!(sps_pps_len >= 18);
        assert_eq!(&sps_pps[0..6], &[0, 0, 0, 1, 0x67, 100], "Annex-B High-profile SPS");
        assert!(sps_pps[..sps_pps_len].windows(5).any(|w| w == [0, 0, 0, 1, 0x68]), "Annex-B PPS present");

        // Verify `Process_AVC` (IDR + P-frame) builder & 64-byte stride alignment check.
        let proc_off = cmd_off + 0x1_0000;
        let proc_job = AveEncodeJob {
            input: AveSurface {
                format: AvePixelFormat::Nv12,
                width: 640,
                height: 360,
                y_iova: 0x100_01e0_0000,
                y_stride: 640,
                uv_iova: 0x100_01e3_8400,
                uv_stride: 640,
            },
            bitstream_iova: 0x100_01f0_0000,
            bitstream_capacity: 0x4_0000,
            pts_100ns: 0,
            force_idr: true,
        };
        write_ave_process_avc(&ring, proc_off, &cfg, &proc_job, 0x100_01f4_0000, 0, 0, Option::<&SimMem>::None, 700, 0x0a).unwrap();
        assert_eq!(ring.r32(proc_off), u32::from(AVE_CMD_PROCESS_AVC));
        assert_eq!(ring.r32(proc_off + 0x20), 0x15, "sub_cmd = 0x15 + slot 0");
        assert_eq!(ring.r32(proc_off + 0x24), 0, "Process_AVC +0x24 = 0");
        assert_eq!(ring.r32(proc_off + 0x2c), 0x0140, "Process_AVC +0x2c = 0x140");
        assert_eq!(read_u64_le(&ring, proc_off + 0x30), 0x02c4_0200, "Process_AVC +0x30");
        assert_eq!(ring.r32(proc_off + 0x099c), 1, "FW-native slice header enable");
        assert_eq!(ring.r32(proc_off + 0x09a8), 2);
        assert_eq!(ring.r32(proc_off + 0x0eb4), 1);
        assert_eq!(ring.r32(proc_off + 0x12bc), 0xffff_ffff);
        assert_eq!(ring.r32(proc_off + 0x1610), 30, "SVERC fps");
        assert_eq!(ring.r32(proc_off + 0x1620), 1_500_000, "SVERC bitrate");
        assert_eq!(ring.r32(proc_off + 0x1680), 3);
        assert_eq!(ring.r32(proc_off + 0x29fc), 0xffff_ffff);
        assert_eq!(read_u64_le(&ring, proc_off + 0x5830), 0x100_01e0_0000);
        assert_eq!(ring.r32(proc_off + 0x5838), 640 * 360);
        assert_eq!(ring.r32(proc_off + 0x583c), 640);
        assert_eq!(ring.r32(proc_off + 0x58e8), 640, "input width");
        assert_eq!(ring.r32(proc_off + 0x58ec), 360, "input height");
        assert_eq!(read_u64_le(&ring, proc_off + 0x61b8), 0x100_01f0_0000);
        assert_eq!(read_u64_le(&ring, proc_off + 0x61c0), 0x100_01f4_0000);
        assert_eq!(ring.r32(proc_off + 0x6238), 5, "frame 0 auto-IDR RC mode");
        assert_eq!(read_u64_le(&ring, proc_off + 0x6268), 30.0f64.to_bits(), "f64 fps");
        assert_eq!(ring.r32(proc_off + 0x6278), AVE_TIMESCALE_HZ);
        let (_, st8) = ipc.submit_and_wait(&ring, &hw, proc_off, AVE_CMD_PROCESS_AVC_BYTES, &clk, 1_000_000_000).unwrap();
        assert_eq!(st8, 0);

        let comp_off = proc_off + 0x8000;
        write_ave_complete_cmd(&ring, comp_off, 0x0a, AveCodec::H264, 0x1234).unwrap();
        assert_eq!(ring.r32(comp_off), u32::from(AVE_CMD_COMPLETE));
        assert_eq!(read_u64_le(&ring, comp_off + 0x08), 0x3e8);
        assert_eq!(ring.r32(comp_off + 0x24), 0);
        assert_eq!(ring.r32(comp_off + 0x2c), 0x0140);
        let (_, st9) = ipc.submit_and_wait(&ring, &hw, comp_off, AVE_CMD_HEADER_BYTES, &clk, 1_000_000_000).unwrap();
        assert_eq!(st9, 0);

        let mut bad_stride_job = proc_job;
        bad_stride_job.input.y_stride = 644;
        assert_eq!(
            write_ave_process_avc(&ring, proc_off, &cfg, &bad_stride_job, 0x100_01f4_0000, 1, 1, Option::<&SimMem>::None, 4, 0x0a),
            Err(AveError::InvalidSurface),
        );

        // Verify `pCodedHeader` (`0xbaa8`) parser for multi-slice H.264 & HEVC outputs.
        let hdr = SimMem(RefCell::new(vec![0u8; AVE_CODED_HEADER_BYTES]));
        hdr.w32(0x0a8, 7);
        hdr.w32(0x0ac, 0);
        hdr.w32(0x118, 2);
        hdr.w32(0x120, 4096);
        hdr.w32(0x128, 32);
        hdr.w32(0x130, 1024);
        hdr.w32(0x138, 16);
        let h264_info = parse_coded_header(&hdr, AveCodec::H264).unwrap();
        assert_eq!(h264_info.frame_num, 7);
        assert!(!h264_info.dropped);
        assert_eq!(h264_info.num_slices, 2);
        assert_eq!(h264_info.total_bytes, 5120);
        let hevc_info = parse_coded_header(&hdr, AveCodec::Hevc).unwrap();
        assert_eq!(hevc_info.total_bytes, 5168);

        // Legacy compatibility helper smoke check.
        let job = AveEncodeJob {
            input: AveSurface {
                format: AvePixelFormat::Nv12,
                width: 640,
                height: 360,
                y_iova: 0x100_019b_c000,
                y_stride: 640,
                uv_iova: 0x100_019f_4400,
                uv_stride: 640,
            },
            bitstream_iova: 0x100_019d_4000,
            bitstream_capacity: 0x3_c000,
            pts_100ns: 0,
            force_idr: true,
        };
        let legacy_bufs = AveSessionBuffers {
            scratch_iova: 0x100_01d3_4000,
            scratch_len: 0xc_0000,
            state_iova: 0x100_01bf_4000,
            state_len: 0x13_c000,
            recon_y_iovas: [0x100_002a_5000, 0x100_0030_9000],
            recon_meta_iovas: [0x100_002a_0000, 0x100_0030_4000],
            me_pool_iovas: [0x100_0036_8000, 0x100_003e_0000, 0x100_0045_8000],
            aux_pool_iovas: [0x100_004d_0000, 0x100_004e_0000, 0x100_004f_0000],
            qp_map_iova: 0x100_019b_4000,
            meta_iova: 0x100_019c_c000,
            hdr_out_iova: 0x100_01a1_0000,
        };
        write_ave_encode_cmd(&ring, &cfg, &legacy_bufs, &job).unwrap();

        shutdown_ave_firmware(&hw, &hw, &hw, &clk, 1_000_000_000).unwrap();
        assert_eq!(hw.clk0.get() & 1, 0);
    }

    #[test]
    fn ave_t8132_dynamic_layout_640x360_and_1920x1080_120fps_match_spec() {
        let l640 = AveStartAvcLayout::for_resolution(640, 360);
        assert_eq!((l640.aligned_w, l640.aligned_h), (640, 368));
        assert_eq!(l640.state_bytes, 0x13_c000);
        assert_eq!(l640.recon_y_data_bytes, 0x3_c000);
        assert_eq!(l640.recon_y_hdr_bytes, 0x4000);
        assert_eq!(l640.recon_c_hdr_bytes, 0x1000);
        assert_eq!(l640.recon_y_data_off, 0x5000);
        assert_eq!(l640.recon_slot_alloc, 0x6_0000);
        assert_eq!(l640.lfs_ref_field_bytes, 0x2_0800);
        assert_eq!(l640.lfs_ref_slot_alloc, 0x2_4000);
        assert_eq!(l640.lfs_result_bytes, 0x1_4000);
        assert_eq!(l640.coded_data_slot_bytes, 0x7_4000);
        assert_eq!(l640.coded_hdr_slot_bytes, 0xc000);
        assert_eq!(l640.colocated_slot_bytes, 0x2_0000);
        assert_eq!(l640.src_neighbor_info_bytes, 0x4000);
        assert_eq!(l640.src_neighbor_pixel_bytes, 0xc000);
        assert_eq!(l640.src_neighbor_data_bytes, 0x4000);
        assert_eq!(l640.ec_data_bytes, 0x3_c000);
        assert_eq!(l640.ec_hdr_bytes, 0x180);
        assert_eq!(l640.ec_slot_alloc, 0x4_0000);

        let l1080 = AveStartAvcLayout::for_resolution(1920, 1080);
        assert_eq!((l1080.aligned_w, l1080.aligned_h), (1920, 1088));
        assert_eq!(l1080.state_bytes, 0x13_c000);
        assert_eq!(l1080.recon_y_data_bytes, 0x20_d000);
        assert_eq!(l1080.recon_y_hdr_bytes, 0x2_0000);
        assert_eq!(l1080.recon_c_hdr_bytes, 0x8000);
        assert_eq!(l1080.recon_c_data_bytes, 0x10_6800);
        assert_eq!(l1080.recon_y_data_off, 0x2_8000);
        assert_eq!(l1080.recon_slot_alloc, 0x33_c000);
        assert_eq!(l1080.lfs_ref_field_bytes, 0x10_a400);
        assert_eq!(l1080.lfs_ref_slot_alloc, 0x10_c000);
        assert_eq!(l1080.lfs_result_bytes, 0xa_4000);
        assert_eq!(l1080.coded_data_slot_bytes, 0x30_0000);
        assert_eq!(l1080.coded_hdr_slot_bytes, 0xc000);
        assert_eq!(l1080.colocated_slot_bytes, 0x10_0000);
        assert_eq!(l1080.src_neighbor_info_bytes, 0x8000);
        assert_eq!(l1080.src_neighbor_pixel_bytes, 0x2_0000);
        assert_eq!(l1080.src_neighbor_data_bytes, 0x4000);
        assert_eq!(l1080.ec_data_bytes, 0x1f_e000);
        assert_eq!(l1080.ec_hdr_bytes, 0x480);
        assert_eq!(l1080.ec_slot_alloc, 0x20_0000);
        assert_eq!(l1080.total_pool_bytes(), 0x025c_0000);

        assert_eq!(ave_h264_level(640, 360, 30), (9, 30));
        assert_eq!(ave_h264_level(1920, 1080, 30), (12, 40));
        assert_eq!(ave_h264_level(1920, 1080, 60), (14, 42));
        assert_eq!(ave_h264_level(1920, 1080, 120), (16, 51));

        let (bufs1080, used) = AveStartAvcBuffers::carve_from_pool(
            &l1080,
            0x100_0200_0000,
            [0x100_0400_0000, 0x100_0430_0000, 0x100_0460_0000],
            [0x100_0490_0000, 0x100_0491_0000, 0x100_0492_0000],
        );
        assert_eq!(used, l1080.internal_pool_bytes());
        assert_eq!(bufs1080.recon_y_iovas[0] - bufs1080.recon_meta_iovas[0], 0x2_8000);
        assert_eq!(bufs1080.out_hdr_iovas[0] - bufs1080.out_ring_iovas[0], 0x1f_e000);

        let ring = SimMem(RefCell::new(vec![0u8; 0x8000]));
        let cfg1080 = AveSessionConfig::desklink_h264(1920, 1080, 120, 12_000);
        write_ave_start_avc(&ring, 0x1000, &cfg1080, &bufs1080, 500, 0x0a).unwrap();
        assert_eq!(ring.r32(0x1000 + 0x0220), 120);
        assert_eq!(ring.r32(0x1000 + 0x0238), 12_000_000);
        assert_eq!(ring.r32(0x1000 + 0x0368), 1920);
        assert_eq!(ring.r32(0x1000 + 0x036c), 1088);
        assert_eq!(ring.r32(0x1000 + 0x0398), 0x20_d000);
        assert_eq!(ring.r32(0x1000 + 0x03a8), 0x2_0000);
        assert_eq!(ring.r32(0x1000 + 0x07d8), 0x10_a400);
        assert_eq!(ring.r32(0x1000 + 0x0d58), 0x30_0000);
        assert_eq!(ring.r32(0x1000 + 0x1418), 0x1f_e000);
        assert_eq!(ring.r32(0x1000 + 0x1428), 0x480);
        assert_eq!(ring.r32(0x1000 + 0x25dc), 1088);
        assert_eq!(ring.r32(0x1000 + 0x2938), 16, "LevelEnum 16 = L5.1 for 1080p120");
        assert_eq!(ring.r32(0x1000 + 0x2d4c), 119);
        assert_eq!(ring.r32(0x1000 + 0x2d50), 67);
        assert_eq!(ring.r32(0x1000 + 0x2db4), 1);
        assert_eq!(ring.r32(0x1000 + 0x2dc4), 4);

        let mut sps_pps = [0u8; 64];
        let n = write_ave_h264_sps_pps_annexb_for_fps(1920, 1080, 120, true, &mut sps_pps);
        assert!(n >= 18);
        assert_eq!(&sps_pps[0..8], &[0, 0, 0, 1, 0x67, 100, 0, 51], "High L5.1 SPS");

        write_ave_halt_cmd(&ring, 0x0200, 0x12345).unwrap();
        assert_eq!(ring.r32(0x0200), u32::from(AVE_CMD_HALT));
        assert_eq!(ring.r32(0x0220), 0xffff_ffff);
        assert_eq!(read_u64_le(&ring, 0x0230), 0x002d_c6c0);
    }

    #[test]
    fn ave_t8132_dynamic_layout_4k_3840x2160_and_tuning_match_spec() {
        use crate::encoder::AveThroughputMode;

        let l4k = AveStartAvcLayout::for_resolution(3840, 2160);
        assert_eq!((l4k.aligned_w, l4k.aligned_h), (3840, 2160));
        assert_eq!(l4k.state_bytes, 0x13_c000);
        assert_eq!(l4k.recon_y_data_bytes, 0x7f_8000);
        assert_eq!(l4k.recon_y_hdr_bytes, 0x8_0000);
        assert_eq!(l4k.recon_c_hdr_bytes, 0x2_0000);
        assert_eq!(l4k.recon_c_data_bytes, 0x3f_c000);
        assert_eq!(l4k.recon_y_data_off, 0xa_0000);
        assert_eq!(l4k.recon_slot_alloc, 0xc9_4000);
        assert_eq!(l4k.lfs_ref_field_bytes, 0x40_b000);
        assert_eq!(l4k.lfs_ref_slot_alloc, 0x40_c000);
        assert_eq!(l4k.lfs_result_bytes, 0x28_0000);
        assert_eq!(l4k.coded_data_slot_bytes, 0xbe_0000);
        assert_eq!(l4k.coded_hdr_slot_bytes, 0xc000);
        assert_eq!(l4k.colocated_slot_bytes, 0x3f_8000);
        assert_eq!(l4k.src_neighbor_info_bytes, 0x1_0000);
        assert_eq!(l4k.src_neighbor_pixel_bytes, 0x3_c000);
        assert_eq!(l4k.src_neighbor_data_bytes, 0x4000);
        assert_eq!(l4k.ec_data_bytes, 0x7f_8000);
        assert_eq!(l4k.ec_hdr_bytes, 0x880);
        assert_eq!(l4k.ec_slot_alloc, 0x7f_c000);
        assert_eq!(l4k.total_pool_bytes(), 0x090e_0000);

        assert_eq!(ave_h264_level(3840, 2160, 30), (16, 51));
        assert_eq!(ave_h264_level(3840, 2160, 60), (17, 52));
        assert_eq!(ave_h264_level(3840, 2160, 120), (18, 60));

        let (bufs4k, used) = AveStartAvcBuffers::carve_from_pool(
            &l4k,
            0x100_0200_0000,
            [0x100_0900_0000, 0x100_09be_0000, 0x100_0a7c_0000],
            [0x100_0b40_0000, 0x100_0b41_0000, 0x100_0b42_0000],
        );
        assert_eq!(used, l4k.internal_pool_bytes());
        assert_eq!(bufs4k.recon_y_iovas[0] - bufs4k.recon_meta_iovas[0], 0xa_0000);

        let ring = SimMem(RefCell::new(vec![0u8; 0x1_0000]));
        let cfg4k = AveSessionConfig::desklink_h264(3840, 2160, 120, 40_000)
            .with_tuning(AveThroughputMode::Ultra1, false, 0);
        write_ave_start_avc(&ring, 0x1000, &cfg4k, &bufs4k, 500, 0x0a).unwrap();
        assert_eq!(ring.r32(0x1000 + 0x02fc), 0, "MaxLookAhead = 0");
        assert_eq!(ring.r32(0x1000 + 0x0368), 3840);
        assert_eq!(ring.r32(0x1000 + 0x036c), 2160);
        assert_eq!(ring.r32(0x1000 + 0x25dc), 2160);
        assert_eq!(ring.r32(0x1000 + 0x2938), 18, "LevelEnum 18 = L6.0 for 4K120");
        assert_eq!(ring.r32(0x1000 + 0x2d4c), 239);
        assert_eq!(ring.r32(0x1000 + 0x2d50), 134);
        assert_eq!(ring.r32(0x1000 + 0x2db4), 0, "zero crop for 3840x2160");
        assert_eq!(ring.r32(0x1000 + 0x2dbc), 0);
        assert_eq!(ring.r32(0x1000 + 0x2dc4), 0);
        assert_eq!(ring.r32(0x1000 + 0x2fd8), 0, "CAVLC mode");

        let job4k = AveEncodeJob {
            input: AveSurface {
                format: AvePixelFormat::Nv12,
                width: 3840,
                height: 2160,
                y_iova: 0x100_0c00_0000,
                y_stride: 3840,
                uv_iova: 0x100_0c7e_9000,
                uv_stride: 3840,
            },
            bitstream_iova: 0x100_0900_0000,
            bitstream_capacity: l4k.coded_data_slot_bytes,
            pts_100ns: 0,
            force_idr: true,
        };
        write_ave_process_avc(&ring, 0x5000, &cfg4k, &job4k, 0x100_0b40_0000, 0, 0, Option::<&SimMem>::None, 700, 0x0a).unwrap();
        assert_eq!(ring.r32(0x5000 + 0x1680), 7, "eThroughputMode = Ultra1 (7)");
        assert_eq!(ring.r32(0x5000 + 0x5838), 0x7e_9000);
        assert_eq!(ring.r32(0x5000 + 0x583c), 3840);
        assert_eq!(ring.r32(0x5000 + 0x5858), 0x3f_4800);
        assert_eq!(ring.r32(0x5000 + 0x585c), 3840);
        assert_eq!(ring.r32(0x5000 + 0x61c8), 0xbe_0000);

        let mut sps_pps = [0u8; 64];
        let n = write_ave_h264_sps_pps_annexb_for_fps(3840, 2160, 120, false, &mut sps_pps);
        assert!(n >= 18);
        assert_eq!(&sps_pps[0..8], &[0, 0, 0, 1, 0x67, 100, 0, 60], "High L6.0 SPS");
    }
}
