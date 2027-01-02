//! Register access for every block of this crate: `MmioSpace` over physical addresses, with a
//! scripted mock for the host tests. The bare-metal kernel supplies the volatile `PhysMmio`
//! implementation so this driver stays 100% safe Rust.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use crate::{SocError, SocResult};
use makepad_os_core::safe_hw::PollError;

/// 32/64-bit register access by physical address, plus the time base the drivers' timeouts use.
pub trait MmioSpace {
    fn read32(&self, addr: u64) -> u32;
    fn write32(&self, addr: u64, value: u32);
    /// Two 32-bit reads, the low word first.
    fn read64(&self, addr: u64) -> u64 {
        u64::from(self.read32(addr)) | u64::from(self.read32(addr + 4)) << 32
    }
    /// Two 32-bit writes, the low word first.
    fn write64(&self, addr: u64, value: u64) {
        self.write32(addr, value as u32);
        self.write32(addr + 4, (value >> 32) as u32);
    }
    /// Busy-waits `us` microseconds.
    fn delay_us(&self, us: u64);
    /// [`MmioSpace::delay_us`], or `Timeout` if the clock did not move that far: the time cannot be
    /// trusted to have passed.
    fn try_delay_us(&self, us: u64) -> SocResult<()> {
        let start = self.now_us();
        self.delay_us(us);
        if self.now_us().wrapping_sub(start) < us { Err(SocError::Timeout) } else { Ok(()) }
    }
    /// Waits at least `us` microseconds for a device that is busy on its own. A binding with
    /// threads sleeps.
    fn pause_us(&self, us: u64) {
        self.delay_us(us)
    }
    /// Sleeps until the device's interrupt, `timeout_us` at most, if this binding can do that now. `arm(true)`
    /// lets the device raise it, and `arm(false)` no more; nobody sleeps if `ready` holds in between. It may end
    /// early, so the caller looks again. False without a sleep: the caller polls.
    fn wait_irq(&self, _timeout_us: u64, _arm: &dyn Fn(bool), _ready: &dyn Fn() -> bool) -> bool {
        false
    }
    /// Whether the driver is to end what it does at its next step, as somebody else needs the device.
    fn must_stop(&self) -> bool {
        false
    }
    /// A monotonic microsecond count, for timeouts.
    fn now_us(&self) -> u64;

    /// `read32(addr) & !clear | set`, written back.
    fn modify32(&self, addr: u64, clear: u32, set: u32) {
        let v = self.read32(addr);
        self.write32(addr, (v & !clear) | set);
    }
}

impl<M: MmioSpace + ?Sized> MmioSpace for &M {
    fn read32(&self, addr: u64) -> u32 {
        (**self).read32(addr)
    }
    fn write32(&self, addr: u64, value: u32) {
        (**self).write32(addr, value)
    }
    fn modify32(&self, addr: u64, clear: u32, set: u32) {
        // Preserve the hardware binding's register lock through borrowed handles.
        (**self).modify32(addr, clear, set)
    }
    fn delay_us(&self, us: u64) {
        (**self).delay_us(us)
    }
    fn try_delay_us(&self, us: u64) -> SocResult<()> {
        (**self).try_delay_us(us)
    }
    fn pause_us(&self, us: u64) {
        (**self).pause_us(us)
    }
    fn wait_irq(&self, timeout_us: u64, arm: &dyn Fn(bool), ready: &dyn Fn() -> bool) -> bool {
        (**self).wait_irq(timeout_us, arm, ready)
    }
    fn must_stop(&self) -> bool {
        (**self).must_stop()
    }
    fn now_us(&self) -> u64 {
        (**self).now_us()
    }
}

/// Polls `done` until it holds or `timeout_us` passes, 1 us apart. A clock that stands still ends it
/// at the first pause, without another look: no result counts that came in a time nobody measured.
pub fn poll_until<M: MmioSpace + ?Sized>(mmio: &M, timeout_us: u64, mut done: impl FnMut() -> bool) -> SocResult<()> {
    makepad_os_core::safe_hw::poll_bounded(
        || mmio.now_us().wrapping_mul(1000),
        timeout_us.saturating_mul(1000),
        u32::try_from(timeout_us).unwrap_or(u32::MAX),
        || {
            if done() { return Ok(Some(())); }
            mmio.try_delay_us(1).map(|()| None).map_err(|_| PollError::BusFault)
        },
        || (),
    ).or_else(|e| if e != PollError::BusFault && done() { Ok(()) } else { Err(SocError::Timeout) })
}

/// The registers a mock device model sees and changes.
#[derive(Default, Debug)]
pub struct MockRegs {
    pub regs: BTreeMap<u64, u32>,
    /// Every write, in order, as the driver issued it (before hiword-mask folding).
    pub writes: Vec<(u64, u32)>,
    /// Ranges `[start, end)` whose registers take Rockchip hiword-mask writes.
    pub hiword_ranges: Vec<(u64, u64)>,
}

impl MockRegs {
    pub fn get(&self, addr: u64) -> u32 {
        self.regs.get(&addr).copied().unwrap_or(0)
    }
    pub fn set(&mut self, addr: u64, value: u32) {
        self.regs.insert(addr, value);
    }
    fn is_hiword(&self, addr: u64) -> bool {
        self.hiword_ranges.iter().any(|&(s, e)| (s..e).contains(&addr))
    }
}

/// A block the mock emulates: it may answer a read or take over a write; `false` / `None`
/// leaves the access to plain register memory.
pub trait MockDevice {
    fn read(&mut self, _regs: &mut MockRegs, _addr: u64) -> Option<u32> {
        None
    }
    fn write(&mut self, _regs: &mut MockRegs, _addr: u64, _value: u32) -> bool {
        false
    }
}

/// No device: plain registers.
#[derive(Default)]
pub struct NoDevice;
impl MockDevice for NoDevice {}

/// Deterministic MMIO for host tests: plain register memory, optional Rockchip hiword-mask
/// semantics, an optional device model, and a clock that only moves when the driver waits or
/// reads (1 us per read, so a polling loop always reaches its timeout).
pub struct MockMmio<D: MockDevice = NoDevice> {
    pub regs: RefCell<MockRegs>,
    pub dev: RefCell<D>,
    now: Cell<u64>,
}

impl Default for MockMmio<NoDevice> {
    fn default() -> Self {
        Self::with_device(NoDevice)
    }
}

impl MockMmio<NoDevice> {
    pub fn new() -> Self {
        Self::default()
    }
}

impl<D: MockDevice> MockMmio<D> {
    pub fn with_device(dev: D) -> Self {
        Self { regs: RefCell::new(MockRegs::default()), dev: RefCell::new(dev), now: Cell::new(0) }
    }
    /// Registers in `[start, start + len)` take `(mask << 16) | value` writes.
    pub fn hiword_range(&self, start: u64, len: u64) {
        self.regs.borrow_mut().hiword_ranges.push((start, start + len));
    }
    pub fn get(&self, addr: u64) -> u32 {
        self.regs.borrow().get(addr)
    }
    pub fn set(&self, addr: u64, value: u32) {
        self.regs.borrow_mut().set(addr, value)
    }
    pub fn writes(&self) -> Vec<(u64, u32)> {
        self.regs.borrow().writes.clone()
    }
    /// The values written to `addr`, in order.
    pub fn writes_to(&self, addr: u64) -> Vec<u32> {
        self.regs.borrow().writes.iter().filter(|w| w.0 == addr).map(|w| w.1).collect()
    }
    pub fn clear_writes(&self) {
        self.regs.borrow_mut().writes.clear()
    }
}

impl<D: MockDevice> MmioSpace for MockMmio<D> {
    fn read32(&self, addr: u64) -> u32 {
        self.now.set(self.now.get() + 1);
        let mut regs = self.regs.borrow_mut();
        if let Some(v) = self.dev.borrow_mut().read(&mut regs, addr) {
            return v;
        }
        regs.get(addr)
    }
    fn write32(&self, addr: u64, value: u32) {
        let mut regs = self.regs.borrow_mut();
        regs.writes.push((addr, value));
        if self.dev.borrow_mut().write(&mut regs, addr, value) {
            return;
        }
        if regs.is_hiword(addr) {
            let mask = value >> 16;
            let old = regs.get(addr);
            regs.set(addr, (old & !mask) | (value & mask & 0xFFFF));
        } else {
            regs.set(addr, value);
        }
    }
    fn delay_us(&self, us: u64) {
        self.now.set(self.now.get() + us);
    }
    fn now_us(&self) -> u64 {
        self.now.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_mmio_plain_hiword_64bit_and_timeouts() {
        let m = MockMmio::new();
        m.write32(0x1000, 0xDEAD_BEEF);
        assert_eq!(m.read32(0x1000), 0xDEAD_BEEF, "plain register");
        m.write64(0x2000, 0x1122_3344_5566_7788);
        assert_eq!(m.writes_to(0x2000), [0x5566_7788], "low word first");
        assert_eq!(m.read64(0x2000), 0x1122_3344_5566_7788, "64-bit read joins two words");

        m.hiword_range(0x3000, 0x100);
        m.set(0x3004, 0x00F0);
        m.write32(0x3004, (0x000F << 16) | 0x0005);
        assert_eq!(m.get(0x3004), 0x00F5, "hiword write changes only masked bits");
        m.write32(0x3004, 0x0000_FFFF);
        assert_eq!(m.get(0x3004), 0x00F5, "a write with an empty mask changes nothing");

        m.modify32(0x1000, 0xFFFF_0000, 0x1);
        assert_eq!(m.get(0x1000), 0xBEEF, "modify clears then sets");

        let t0 = m.now_us();
        assert_eq!(poll_until(&m, 50, || false), Err(SocError::Timeout), "a condition that never holds times out");
        assert!(m.now_us() - t0 >= 50, "the mock clock moved by the timeout");
        assert_eq!(poll_until(&m, 50, || true), Ok(()), "a held condition returns at once");

        /// A clock that stops at 10 us.
        struct Stops(MockMmio);
        impl MmioSpace for Stops {
            fn read32(&self, addr: u64) -> u32 { self.0.read32(addr) }
            fn write32(&self, addr: u64, value: u32) { self.0.write32(addr, value) }
            fn delay_us(&self, us: u64) { self.0.delay_us(us) }
            fn now_us(&self) -> u64 { self.0.now_us().min(10) }
        }
        let m = Stops(MockMmio::new());
        assert_eq!((m.try_delay_us(7), MmioSpace::try_delay_us(&&m, 7)), (Ok(()), Err(SocError::Timeout)), "stopped halfway");
        let mut looks = 0;
        assert_eq!(poll_until(&m, 1_000_000, || { looks += 1; looks > 1 }), Err(SocError::Timeout));
        assert_eq!(looks, 1, "a stopped clock ends it before the look that would pass");
    }
}
