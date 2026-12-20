//! VideoCore property channel, docs/hw-specs/rpi5-bcm2712-soc.md §§2.5, 4.3.
//! One outstanding message, one tag per transaction. Keep a timed-out buffer
//! reserved until the matching reply arrives, even across a later call.

use makepad_os_core::{drv::Mmio, safe_hw::poll_bounded};

pub const BASE: u64 = 0x10_7c01_3880;
const READ: u32 = 0;
const RX_STATUS: u32 = 0x18;
const WRITE: u32 = 0x20;
const TX_STATUS: u32 = 0x38;
const FULL: u32 = 1 << 31;
const EMPTY: u32 = 1 << 30;
const CHANNEL: u32 = 8;
const SUCCESS: u32 = 1 << 31;
const LINE: usize = 64;
const TIMEOUT_NS: u64 = 100_000_000;
const SPIN_LIMIT: u32 = 10_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    FirmwareRevision,
    BoardRevision,
    MacAddress,
    ArmMemory,
    /// Supply the firmware-specific read tag. The BCM2712 card doesn't
    /// assign a number to the legacy VC memory query.
    VcMemory(u32),
    ClockRate(u32),
    SetClockRate { id: u32, hz: u32 },
    Temperature(u32),
    PowerState(u32),
    SetPowerState { id: u32, on: bool, wait: bool },
    SetRebootFlags(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Value(u32),
    Mac([u8; 6]),
    Memory { base: u32, size: u32 },
}

impl Reply {
    pub fn value(self) -> Option<u32> {
        if let Self::Value(value) = self { Some(value) } else { None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Timeout,
    Rejected,
    Malformed,
}

type Message = [u32; 8];

impl Tag {
    fn request(self) -> Message {
        // Tag id, capacity in bytes, used input bytes, input words.
        let (tag, capacity, len, a, b) = match self {
            Self::FirmwareRevision => (0x0000_0001, 4, 0, 0, 0),
            Self::BoardRevision => (0x0001_0002, 4, 0, 0, 0),
            Self::MacAddress => (0x0001_0003, 8, 0, 0, 0),
            Self::ArmMemory => (0x0001_0005, 8, 0, 0, 0),
            Self::VcMemory(tag) => (tag, 8, 0, 0, 0),
            Self::ClockRate(id) => (0x0003_0002, 8, 4, id, 0),
            Self::SetClockRate { id, hz } => (0x0003_8002, 8, 8, id, hz),
            Self::Temperature(id) => (0x0003_0006, 8, 4, id, 0),
            Self::PowerState(id) => (0x0002_0001, 8, 4, id, 0),
            Self::SetPowerState { id, on, wait } => (0x0002_8001, 8, 8, id, u32::from(on) | (u32::from(wait) << 1)),
            Self::SetRebootFlags(flags) => (0x0003_8064, 4, 4, flags, 0),
        };
        [24 + capacity, 0, tag, capacity, len, a, b, 0]
    }

    fn parse(self, words: Message) -> Result<Reply, Error> {
        let request = self.request();
        if words[1] != SUCCESS { return Err(Error::Rejected); }
        let length = if self == Self::MacAddress { 6 } else { request[3] };
        if words[0] != request[0] || words[2] != request[2] || words[3] != request[3]
            || words[4] != (SUCCESS | length) || words[request[0] as usize / 4 - 1] != 0
        {
            return Err(Error::Malformed);
        }
        let (a, b) = (words[5], words[6]);
        match self {
            Self::MacAddress => {
                let [m0, m1, m2, m3] = a.to_le_bytes();
                let [m4, m5, ..] = b.to_le_bytes();
                Ok(Reply::Mac([m0, m1, m2, m3, m4, m5]))
            }
            Self::ArmMemory | Self::VcMemory(_) => Ok(Reply::Memory { base: a, size: b }),
            Self::FirmwareRevision | Self::BoardRevision => Ok(Reply::Value(a)),
            // Check the returned device, sensor, clock or reboot flags.
            _ if a != request[5] => Err(Error::Rejected),
            Self::SetRebootFlags(_) => Ok(Reply::Value(a)),
            _ => Ok(Reply::Value(b)),
        }
    }
}

pub struct Mailbox<M> {
    regs: M,
    word: u32,
    va: u64,
    pending: bool,
}

impl<M: Mmio> Mailbox<M> {
    /// # Safety
    /// The caller owns the FIFO pair and one dedicated, mapped cache line
    /// at `va` backed by physical RAM at `pa`. Both remain reserved through
    /// the last reply, including a delayed reply after a timeout.
    pub unsafe fn new(regs: M, pa: u64, va: u64) -> Option<Self> {
        if pa > (1 << 30) - LINE as u64 || va == 0 || va.checked_add(LINE as u64).is_none()
            || (pa | va) % LINE as u64 != 0
        {
            return None;
        }
        Some(Self { regs, word: pa as u32 | CHANNEL, va, pending: false })
    }

    fn receive(&mut self, now_ns: impl Fn() -> u64) -> Result<(), Error> {
        poll_bounded(now_ns, TIMEOUT_NS, SPIN_LIMIT, || {
            let ready = self.regs.r32(RX_STATUS) & EMPTY == 0 && self.regs.r32(READ) == self.word;
            Ok(ready.then_some(()))
        }, core::hint::spin_loop).map_err(|_| Error::Timeout)?;
        #[cfg(target_os = "none")]
        crate::arch::arm64::mmu::dcache_invalidate_range(self.va, LINE);
        self.pending = false;
        Ok(())
    }

    pub fn call(&mut self, tag: Tag, now_ns: impl Fn() -> u64) -> Result<Reply, Error> {
        if self.pending { self.receive(&now_ns)?; }
        poll_bounded(&now_ns, TIMEOUT_NS, SPIN_LIMIT,
            || Ok((self.regs.r32(TX_STATUS) & FULL == 0).then_some(())),
            core::hint::spin_loop).map_err(|_| Error::Timeout)?;

        let buffer = self.va as *mut Message;
        // SAFETY: new guarantees this mapped line. No DMA is outstanding.
        unsafe { buffer.write_volatile(tag.request()) };
        #[cfg(target_os = "none")]
        crate::arch::arm64::mmu::dcache_clean_range(self.va, LINE);
        self.pending = true;
        self.regs.w32(WRITE, self.word);
        self.receive(now_ns)?;
        // SAFETY: the matching return word transfers ownership back to the CPU.
        tag.parse(unsafe { buffer.read_volatile() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::uart_pl011::mock::Registers;
    use core::cell::Cell;

    fn response(tag: Tag, a: u32, b: u32) -> Message {
        let mut words = tag.request();
        words[1] = SUCCESS;
        words[4] = SUCCESS | if tag == Tag::MacAddress { 6 } else { words[3] };
        words[5] = a;
        words[6] = b;
        words
    }

    #[test]
    fn revisions_memory_and_mac_keep_wire_order() {
        for (tag, id) in [(Tag::FirmwareRevision, 1), (Tag::BoardRevision, 0x10002)] {
            assert_eq!(tag.request(), [28, 0, id, 4, 0, 0, 0, 0]);
            assert_eq!(tag.parse(response(tag, 42, 0)), Ok(Reply::Value(42)));
        }
        // Synthetic id exercises a platform-provided VC memory tag.
        for (tag, id) in [(Tag::ArmMemory, 0x10005), (Tag::VcMemory(0x1ff00), 0x1ff00)] {
            assert_eq!(tag.request(), [32, 0, id, 8, 0, 0, 0, 0]);
            assert_eq!(tag.parse(response(tag, 1024, 4096)), Ok(Reply::Memory { base: 1024, size: 4096 }));
        }
        let mac = Tag::MacAddress;
        assert_eq!(mac.request(), [32, 0, 0x10003, 8, 0, 0, 0, 0]);
        assert_eq!(mac.parse(response(mac, 0x4433_2211, 0xffff_6655)),
            Ok(Reply::Mac([0x11, 0x22, 0x33, 0x44, 0x55, 0x66])));
    }

    #[test]
    fn clock_power_and_temperature_check_echoed_id() {
        for (tag, wire, id, length, arg) in [
            (Tag::ClockRate(5), 0x30002, 5, 4, 0),
            (Tag::ClockRate(3), 0x30002, 3, 4, 0),
            (Tag::ClockRate(2), 0x30002, 2, 4, 0),
            (Tag::SetClockRate { id: 5, hz: 400_000_000 }, 0x38002, 5, 8, 400_000_000),
            (Tag::PowerState(3), 0x20001, 3, 4, 0),
            (Tag::SetPowerState { id: 0, on: true, wait: true }, 0x28001, 0, 8, 3),
            (Tag::Temperature(0), 0x30006, 0, 4, 0),
        ] {
            assert_eq!(tag.request(), [32, 0, wire, 8, length, id, arg, 0]);
            assert_eq!(tag.parse(response(tag, id, 123)).unwrap().value(), Some(123));
            assert_eq!(tag.parse(response(tag, id + 1, 123)), Err(Error::Rejected));
        }
    }

    #[test]
    fn tryboot_requires_success_matching_flag_length_and_end_tag() {
        let tag = Tag::SetRebootFlags(1);
        assert_eq!(tag.request(), [28, 0, 0x38064, 4, 4, 1, 0, 0]);
        let good = response(tag, 1, 0);
        assert_eq!(tag.parse(good), Ok(Reply::Value(1)));
        for (index, bad) in [(0, 32), (1, SUCCESS | 1), (2, 0x30064), (3, 8), (4, 4),
            (4, SUCCESS | 3), (4, SUCCESS | 5), (5, 0), (6, 1)]
        {
            let mut words = good;
            words[index] = bad;
            assert!(tag.parse(words).is_err());
        }
    }

    #[repr(align(64))]
    struct Line(Cell<Message>);

    #[test]
    fn channel_eight_uses_low_physical_address_and_matches_whole_word() {
        let regs = Registers::default();
        let line = Line(Cell::new([0; 8]));
        let va = line.0.as_ptr() as u64;
        // SAFETY: the mock has exclusive use of the aligned line.
        let create = |pa, addr| unsafe { Mailbox::new(&regs, pa, addr) };
        assert!(create(1 << 30, va).is_none());
        assert!(create(0x1010, va).is_none());
        assert!(create(0x1000, va + 1).is_none());
        let mut channel = create(0x1000, va).unwrap();
        let time = Cell::new(0);
        let tag = Tag::BoardRevision;
        let reply = channel.call(tag, || {
            let t = time.replace(time.get() + 1);
            if regs.r32(WRITE) != 0 {
                assert_eq!(regs.r32(WRITE), 0x1008);
                regs.set(READ, match t {
                    2 | 3 => 0x1001, // wrong channel
                    4 => 0x2008, // wrong buffer
                    _ => {
                        assert_eq!(line.0.get(), tag.request());
                        line.0.set(response(tag, 42, 0));
                        0x1008
                    }
                });
            }
            t
        });
        assert_eq!(reply, Ok(Reply::Value(42)));
        assert_eq!(&*regs.writes.borrow(), &[(WRITE, 0x1008)]);
    }

    #[test]
    fn tx_timeout_and_late_reply_do_not_race_dma() {
        let regs = Registers::default();
        let line = Line(Cell::new([0; 8]));
        // SAFETY: the mock has exclusive use of the aligned line.
        let mut channel = unsafe { Mailbox::new(&regs, 0x1000, line.0.as_ptr() as u64) }.unwrap();
        let time = Cell::new(0);
        let tick = || time.replace(time.get() + TIMEOUT_NS / 2);
        regs.set(TX_STATUS, FULL);
        assert_eq!(channel.call(Tag::BoardRevision, tick), Err(Error::Timeout));
        assert!(regs.writes.borrow().is_empty());
        regs.set(TX_STATUS, 0);
        regs.set(RX_STATUS, EMPTY);
        assert_eq!(channel.call(Tag::MacAddress, tick), Err(Error::Timeout));
        assert_eq!(channel.call(Tag::FirmwareRevision, tick), Err(Error::Timeout));
        assert_eq!(line.0.get(), Tag::MacAddress.request());
        assert_eq!(regs.writes.borrow().len(), 1);
        regs.set(RX_STATUS, 0);
        regs.set(READ, 0x1008);
        assert_eq!(channel.call(Tag::FirmwareRevision, tick), Err(Error::Rejected));
        assert_eq!(regs.writes.borrow().len(), 2);
    }
}
