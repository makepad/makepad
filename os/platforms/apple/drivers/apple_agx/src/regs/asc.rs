//! `gfx-asc@2600000` (`iop,ascwrap-v6`) CPU control, 128-bit mailbox, and `IORVBAR` registers.
//!
//! Offsets follow `docs/hw-specs/apple-m4-agx-g16g.md` §3.1 (`[PUBLIC-HW-DOC]`): M4
//! `AppleASCWrapV6` keeps CPU control at `+0x0040..+0x0048` but shifts every mailbox register by a
//! flat `+0x8000` from the M1–M3 `ascwrap-v4` layout. Live `t8132` access is a §6 P0 probe item.
#![forbid(unsafe_code)]

use super::{AgxMemError, AgxMmio, GFX_ASC_COMPANION_SIZE, GFX_ASC_MMIO_SIZE};

/// Idle control: bit `0` requests an idle check (only when the DT carries `idle-ctrl-check`).
pub const GFX_ASC_IDLE_CTRL: u32 = 0x0040;
pub const GFX_ASC_IDLE_CHECK_REQUEST: u32 = 1 << 0;
/// CPU control: bit `4` runs the coprocessor CPU.
pub const GFX_ASC_CPU_CTRL: u32 = 0x0044;
pub const GFX_ASC_CPU_RUN: u32 = 1 << 4;
/// Idle status: the coprocessor is idle when the low two bits read 2.
pub const GFX_ASC_IDLE_STATUS: u32 = 0x0048;
pub const GFX_ASC_IDLE_STATUS_MASK: u32 = 0x3;

/// Flat `AppleASCWrapV6` mailbox shift over the M1–M3 `ascwrap-v4` offsets.
pub const GFX_ASC_MBOX_SHIFT: u32 = 0x8000;
/// Inbox (AP -> coprocessor) and outbox (coprocessor -> AP) control & status.
pub const GFX_ASC_INBOX_CTRL: u32 = GFX_ASC_MBOX_SHIFT + 0x110;
pub const GFX_ASC_OUTBOX_CTRL: u32 = GFX_ASC_MBOX_SHIFT + 0x114;
/// Mailbox data words: `DATA0` carries the payload, `DATA1` the endpoint in `bits[7:0]`.
pub const GFX_ASC_INBOX_DATA0: u32 = GFX_ASC_MBOX_SHIFT + 0x800;
pub const GFX_ASC_INBOX_DATA1: u32 = GFX_ASC_MBOX_SHIFT + 0x808;
pub const GFX_ASC_OUTBOX_DATA0: u32 = GFX_ASC_MBOX_SHIFT + 0x830;
pub const GFX_ASC_OUTBOX_DATA1: u32 = GFX_ASC_MBOX_SHIFT + 0x838;
pub const GFX_ASC_MAILBOX_ITEM_SIZE: usize = 16;

/// Control bits shared by `INBOX_CTRL` and `OUTBOX_CTRL`; `FULL` is an inbox bit and the item
/// count an outbox field.
pub const GFX_ASC_MBOX_ENABLE: u32 = 1 << 0;
pub const GFX_ASC_INBOX_FULL: u32 = 1 << 16;
pub const GFX_ASC_MBOX_EMPTY: u32 = 1 << 17;
pub const GFX_ASC_MBOX_UNDERFLOW_MASK: u32 = 0x3 << 18;
pub const GFX_ASC_OUTBOX_COUNT_SHIFT: u32 = 20;
pub const GFX_ASC_OUTBOX_COUNT_MASK: u32 = 0xf << GFX_ASC_OUTBOX_COUNT_SHIFT;

/// `IORVBAR`: the 64-bit register at `gfx-asc reg[1]` (`GFX_ASC_COMPANION_BASE`) offset `0`.
pub const GFX_ASC_IORVBAR_OFFSET: u32 = 0x0;
/// `IORVBAR` lock bit; it tracks iBoot-preloaded versus AP-loaded firmware.
pub const GFX_ASC_IORVBAR_LOCK_BIT: u64 = 1 << 0;

const _: () = assert!(GFX_ASC_OUTBOX_DATA1 as u64 + 8 <= GFX_ASC_MMIO_SIZE);
const _: () = assert!((GFX_ASC_INBOX_DATA1 + 8 - GFX_ASC_INBOX_DATA0) as usize == GFX_ASC_MAILBOX_ITEM_SIZE);
const _: () = assert!(GFX_ASC_IORVBAR_OFFSET as u64 + 8 <= GFX_ASC_COMPANION_SIZE);

/// `AppleASCWrapV6` CPU control and 128-bit mailbox; `mmio` is mapped at `GFX_ASC_MMIO_BASE`.
///
/// Writing `INBOX_DATA1` posts a message and reading `OUTBOX_DATA1` pops one, so `DATA0` is
/// always accessed first. Both data words use single 64-bit transactions, and mutating/popping
/// methods take `&mut self` so callers cannot interleave `DATA0` and `DATA1` accesses.
pub struct GfxAscMailbox<'a, M: AgxMmio> {
    mmio: &'a M,
    dsb_sy: &'a dyn Fn(),
}

impl<'a, M: AgxMmio> GfxAscMailbox<'a, M> {
    pub const fn new(mmio: &'a M, dsb_sy: &'a dyn Fn()) -> Self {
        Self { mmio, dsb_sy }
    }

    pub fn enable_inbox(&mut self) {
        self.set_bits(GFX_ASC_INBOX_CTRL, GFX_ASC_MBOX_ENABLE);
    }

    pub fn enable_outbox(&mut self) {
        self.set_bits(GFX_ASC_OUTBOX_CTRL, GFX_ASC_MBOX_ENABLE);
    }

    /// Sets the CPU run bit (`0x0044 |= 0x10`), keeping the other control bits.
    pub fn start_cpu(&mut self) {
        self.set_bits(GFX_ASC_CPU_CTRL, GFX_ASC_CPU_RUN);
    }

    /// Returns `true` when the CPU run bit is set.
    pub fn is_cpu_running(&self) -> bool {
        self.mmio.r32(GFX_ASC_CPU_CTRL) & GFX_ASC_CPU_RUN != 0
    }

    /// Requests an idle check (`0x0040 |= 1`); only valid when the DT carries `idle-ctrl-check`.
    pub fn request_idle_check(&mut self) {
        self.set_bits(GFX_ASC_IDLE_CTRL, GFX_ASC_IDLE_CHECK_REQUEST);
    }

    /// Returns `true` when the cold idle status (`0x0048 bits[1:0]`) is set.
    pub fn is_idle(&self) -> bool {
        self.mmio.r32(GFX_ASC_IDLE_STATUS) & GFX_ASC_IDLE_STATUS_MASK == 2
    }

    /// Returns `true` when the coprocessor inbox has room for one more message.
    pub fn can_send(&self) -> bool {
        self.mmio.r32(GFX_ASC_INBOX_CTRL) & GFX_ASC_INBOX_FULL == 0
    }

    /// Messages waiting in the outbox (`OUTBOX_CTRL bits[23:20]`).
    pub fn outbox_count(&self) -> u8 {
        ((self.mmio.r32(GFX_ASC_OUTBOX_CTRL) & GFX_ASC_OUTBOX_COUNT_MASK) >> GFX_ASC_OUTBOX_COUNT_SHIFT) as u8
    }

    /// Returns `true` when either FIFO reports an underflow (`bits[19:18]` of its control register).
    pub fn has_underflow(&self) -> bool {
        let flags = self.mmio.r32(GFX_ASC_INBOX_CTRL) | self.mmio.r32(GFX_ASC_OUTBOX_CTRL);
        flags & GFX_ASC_MBOX_UNDERFLOW_MASK != 0
    }

    /// Posts `payload` to endpoint `ep`; [`AgxMemError::Busy`] (nothing written) when the inbox is full.
    pub fn send_msg(&mut self, ep: u8, payload: u64) -> Result<(), AgxMemError> {
        if !self.can_send() {
            return Err(AgxMemError::Busy);
        }
        (self.dsb_sy)();
        self.mmio.w64(GFX_ASC_INBOX_DATA0, payload);
        self.mmio.w64(GFX_ASC_INBOX_DATA1, u64::from(ep));
        Ok(())
    }

    /// Pops the next `(endpoint, payload)` message, or `None` when the outbox is empty.
    pub fn try_recv_msg(&mut self) -> Option<(u8, u64)> {
        if self.mmio.r32(GFX_ASC_OUTBOX_CTRL) & GFX_ASC_MBOX_EMPTY != 0 {
            return None;
        }
        let payload = self.mmio.r64(GFX_ASC_OUTBOX_DATA0);
        let route = self.mmio.r64(GFX_ASC_OUTBOX_DATA1);
        (self.dsb_sy)();
        Some(((route & 0xff) as u8, payload))
    }

    fn set_bits(&mut self, off: u32, bits: u32) {
        let val = self.mmio.r32(off);
        self.mmio.w32(off, val | bits);
    }
}

/// Read-only `IORVBAR` accessor; `mmio` is mapped at `GFX_ASC_COMPANION_BASE` (`gfx-asc reg[1]`).
pub struct GfxAscIorvbar<'a, M: AgxMmio> {
    mmio: &'a M,
}

impl<'a, M: AgxMmio> GfxAscIorvbar<'a, M> {
    pub const fn new(mmio: &'a M) -> Self {
        Self { mmio }
    }

    pub fn read(&self) -> u64 {
        self.mmio.r64(GFX_ASC_IORVBAR_OFFSET)
    }

    /// Returns `true` when the lock bit (`bit 0`) is set.
    pub fn is_locked(&self) -> bool {
        self.read() & GFX_ASC_IORVBAR_LOCK_BIT != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regs::mock::MockAgxMmio;

    #[test]
    fn asc_v6_offsets_shift_the_v4_mailbox_by_0x8000() {
        let v4: [u32; 6] = [0x110, 0x114, 0x800, 0x808, 0x830, 0x838];
        let v6 = [
            GFX_ASC_INBOX_CTRL, GFX_ASC_OUTBOX_CTRL, GFX_ASC_INBOX_DATA0, GFX_ASC_INBOX_DATA1,
            GFX_ASC_OUTBOX_DATA0, GFX_ASC_OUTBOX_DATA1,
        ];
        for (old, new) in v4.iter().zip(v6) {
            assert_eq!(new, old + 0x8000);
        }
        assert_eq!(v6, [0x8110, 0x8114, 0x8800, 0x8808, 0x8830, 0x8838]);
        assert_eq!((GFX_ASC_IDLE_CTRL, GFX_ASC_CPU_CTRL, GFX_ASC_IDLE_STATUS), (0x40, 0x44, 0x48));
        assert_eq!(GFX_ASC_CPU_RUN, 0x10);
        assert_eq!((GFX_ASC_INBOX_FULL, GFX_ASC_MBOX_EMPTY), (0x1_0000, 0x2_0000));
        assert_eq!((GFX_ASC_MBOX_UNDERFLOW_MASK, GFX_ASC_OUTBOX_COUNT_MASK), (0xc_0000, 0xf0_0000));
    }

    #[test]
    fn send_refuses_full_inbox_and_posts_data0_before_data1() {
        let mmio = MockAgxMmio::new();
        let mut mbox = GfxAscMailbox::new(&mmio, &|| {});
        mmio.set(GFX_ASC_INBOX_CTRL, GFX_ASC_MBOX_ENABLE | GFX_ASC_INBOX_FULL);
        assert!(!mbox.can_send());
        assert_eq!(mbox.send_msg(0x20, 0x1234), Err(AgxMemError::Busy));
        assert!(mmio.writes64().is_empty());
        assert!(mmio.writes().is_empty());

        mmio.set(GFX_ASC_INBOX_CTRL, GFX_ASC_MBOX_ENABLE | GFX_ASC_MBOX_EMPTY);
        mbox.send_msg(0x20, 0x0081_0c00_0020_0000).unwrap();
        assert!(mmio.writes().is_empty());
        assert_eq!(mmio.writes64(), [
            (GFX_ASC_INBOX_DATA0, 0x0081_0c00_0020_0000),
            (GFX_ASC_INBOX_DATA1, 0x20),
        ]);
    }

    #[test]
    fn recv_reports_empty_then_pops_data0_before_data1() {
        let mmio = MockAgxMmio::new();
        let mut mbox = GfxAscMailbox::new(&mmio, &|| {});
        mmio.set(GFX_ASC_OUTBOX_CTRL, GFX_ASC_MBOX_ENABLE | GFX_ASC_MBOX_EMPTY);
        assert_eq!(mbox.try_recv_msg(), None);
        assert_eq!(mmio.reads(), [GFX_ASC_OUTBOX_CTRL]);
        assert!(mmio.reads64().is_empty());

        mmio.set(GFX_ASC_OUTBOX_CTRL, GFX_ASC_MBOX_ENABLE | (2 << GFX_ASC_OUTBOX_COUNT_SHIFT));
        mmio.set64(GFX_ASC_OUTBOX_DATA0, 0x0020_0000_0000_0042);
        mmio.set64(GFX_ASC_OUTBOX_DATA1, 0x0000_0120);
        assert_eq!(mbox.outbox_count(), 2);
        assert_eq!(mbox.try_recv_msg(), Some((0x20, 0x0020_0000_0000_0042)));
        assert_eq!(mmio.reads()[1..], [GFX_ASC_OUTBOX_CTRL, GFX_ASC_OUTBOX_CTRL]);
        assert_eq!(mmio.reads64(), [GFX_ASC_OUTBOX_DATA0, GFX_ASC_OUTBOX_DATA1]);
    }

    #[test]
    fn cpu_run_idle_enable_and_iorvbar_lock() {
        let mmio = MockAgxMmio::new();
        let mut mbox = GfxAscMailbox::new(&mmio, &|| {});
        mmio.set(GFX_ASC_CPU_CTRL, 0x3);
        assert!(!mbox.is_cpu_running());
        mbox.start_cpu();
        assert_eq!(mmio.get(GFX_ASC_CPU_CTRL), 0x13);
        assert!(mbox.is_cpu_running());

        mbox.request_idle_check();
        assert_eq!(mmio.get(GFX_ASC_IDLE_CTRL), 1);
        for (status, idle) in [(0, false), (1, false), (2, true), (3, false), (4, false)] {
            mmio.set(GFX_ASC_IDLE_STATUS, status);
            assert_eq!(mbox.is_idle(), idle, "idle status {status:#x}");
        }

        mbox.enable_inbox();
        mbox.enable_outbox();
        assert_eq!(mmio.get(GFX_ASC_INBOX_CTRL) & GFX_ASC_MBOX_ENABLE, 1);
        assert_eq!(mmio.get(GFX_ASC_OUTBOX_CTRL) & GFX_ASC_MBOX_ENABLE, 1);
        assert!(!mbox.has_underflow());
        mmio.set(GFX_ASC_OUTBOX_CTRL, 1 << 18);
        assert!(mbox.has_underflow());

        let iorvbar = MockAgxMmio::new();
        iorvbar.set64(GFX_ASC_IORVBAR_OFFSET, 0x0040_0000);
        assert!(!GfxAscIorvbar::new(&iorvbar).is_locked());
        iorvbar.set64(GFX_ASC_IORVBAR_OFFSET, 0x1_0040_0001);
        let reg1 = GfxAscIorvbar::new(&iorvbar);
        assert_eq!(reg1.read(), 0x1_0040_0001);
        assert!(reg1.is_locked());
        assert_eq!(
            iorvbar.reads64(),
            [GFX_ASC_IORVBAR_OFFSET, GFX_ASC_IORVBAR_OFFSET, GFX_ASC_IORVBAR_OFFSET]
        );
    }
}
