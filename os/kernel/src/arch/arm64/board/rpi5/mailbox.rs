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
    /// The rate the firmware last set, not necessarily the live one.
    ClockRate(u32),
    MeasuredClockRate(u32),
    MaxClockRate(u32),
    SetClockRate { id: u32, hz: u32 },
    Temperature(u32),
    /// Bits as in [`Throttled`].
    Throttled,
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
            Self::MeasuredClockRate(id) => (0x0003_0047, 8, 4, id, 0),
            Self::MaxClockRate(id) => (0x0003_0004, 8, 4, id, 0),
            Self::SetClockRate { id, hz } => (0x0003_8002, 8, 8, id, hz),
            Self::Temperature(id) => (0x0003_0006, 8, 4, id, 0),
            Self::Throttled => (0x0003_0046, 4, 4, 0, 0),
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
            Self::Throttled if a == u32::MAX => Err(Error::Malformed),
            Self::FirmwareRevision | Self::BoardRevision | Self::Throttled => Ok(Reply::Value(a)),
            // Check the returned device, sensor, clock or reboot flags.
            _ if a != request[5] => Err(Error::Rejected),
            Self::SetRebootFlags(_) => Ok(Reply::Value(a)),
            _ => Ok(Reply::Value(b)),
        }
    }
}

/// Firmware clock id of the A76 cores.
pub const ARM_CLOCK: u32 = 3;

/// Bits 0..=3: under-voltage, frequency capped, throttled, soft temperature
/// limit. Bits 16..=19: the same, latched since boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Throttled(pub u32);

impl Throttled {
    const UNDER_VOLTAGE: u32 = 1;
    fn active(self) -> u32 { self.0 & 0xf }
    fn since_boot(self) -> u32 { self.0 >> 16 & 0xf }
}

/// A rate no clock runs at is a reply without an answer.
pub fn plausible_hz(hz: u32) -> Option<u32> { (hz != 0 && hz != u32::MAX).then_some(hz) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockChange {
    pub asked_hz: u32,
    /// `None`: the firmware refused or did not answer.
    pub set_hz: Option<u32>,
    pub measured_hz: Option<u32>,
    pub throttled: Throttled,
}

/// Runs the ARM clock at the firmware's maximum while nothing throttles, and at
/// the boot rate otherwise. Each `poll` is one look at the throttle bits.
///
/// Heat passes, so the maximum returns after `RECOVERY_POLLS` clean polls. A
/// supply that sagged at the maximum would sag again: the boot rate then stays.
#[derive(Debug, PartialEq, Eq)]
pub struct ArmClock {
    boot_hz: u32,
    max_hz: u32,
    /// The policy's rate, and the last one the firmware was asked for.
    want_hz: u32,
    asked_hz: u32,
    /// Latched bits already acted on.
    seen: u32,
    clean_polls: u32,
    weak_supply: bool,
}

impl ArmClock {
    pub const RECOVERY_POLLS: u32 = 60;

    /// `None` when either rate is unknown or the clock already runs at its maximum.
    pub fn new(current_hz: Option<u32>, max_hz: Option<u32>) -> Option<Self> {
        let boot_hz = current_hz.and_then(plausible_hz)?;
        let max_hz = max_hz.and_then(plausible_hz).filter(|&max| max > boot_hz)?;
        Some(Self { boot_hz, max_hz, want_hz: boot_hz, asked_hz: boot_hz,
            // What happened before the first poll is history, not a verdict on the maximum.
            seen: 0xf, clean_polls: Self::RECOVERY_POLLS - 1, weak_supply: false })
    }

    fn decide(&mut self, bits: Throttled) -> u32 {
        let boosted = self.want_hz == self.max_hz;
        // The latched bits catch an event that came and went between two polls.
        let events = bits.active() | (bits.since_boot() & !self.seen);
        self.seen = bits.since_boot();
        self.clean_polls = if events == 0 { self.clean_polls.saturating_add(1) } else { 0 };
        self.weak_supply |= boosted && events & Throttled::UNDER_VOLTAGE != 0;
        let raise = boosted || self.clean_polls >= Self::RECOVERY_POLLS;
        if events == 0 && raise && !self.weak_supply { self.max_hz } else { self.boot_hz }
    }

    /// `ask` sends one tag. Returns what changed. Without a throttle reading
    /// nothing does. An unanswered rollback is repeated by the next poll, an
    /// unanswered raise is not, and counts as raised since it may have happened.
    pub fn poll(&mut self, mut ask: impl FnMut(Tag) -> Option<u32>) -> Option<ClockChange> {
        let throttled = Throttled(ask(Tag::Throttled)?);
        let want = self.decide(throttled);
        let changed = want != self.want_hz;
        self.want_hz = want;
        if want == self.asked_hz { return None; }
        let set_hz = ask(Tag::SetClockRate { id: ARM_CLOCK, hz: want }).and_then(plausible_hz);
        if set_hz.is_some() || want == self.max_hz { self.asked_hz = want; }
        if !changed && set_hz.is_none() { return None; }
        let measured_hz = ask(Tag::MeasuredClockRate(ARM_CLOCK)).and_then(plausible_hz);
        Some(ClockChange { asked_hz: want, set_hz, measured_hz, throttled })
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
            (Tag::MeasuredClockRate(3), 0x30047, 3, 4, 0),
            (Tag::MaxClockRate(3), 0x30004, 3, 4, 0),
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

    #[test]
    fn throttled_is_one_word_and_refuses_malformed_replies() {
        let tag = Tag::Throttled;
        assert_eq!(tag.request(), [28, 0, 0x30046, 4, 4, 0, 0, 0]);
        for bits in [0, 0x5_0005, 0xf_000f] {
            assert_eq!(tag.parse(response(tag, bits, 0)), Ok(Reply::Value(bits)));
        }
        assert_eq!(tag.parse(response(tag, u32::MAX, 0)), Err(Error::Malformed));
        for tag in [tag, Tag::ClockRate(3), Tag::MeasuredClockRate(3), Tag::MaxClockRate(3),
            Tag::SetClockRate { id: 3, hz: MAX }]
        {
            for words in [[0; 8], [u32::MAX; 8], tag.request()] { assert!(tag.parse(words).is_err()); }
            for (index, bad) in [(1, SUCCESS | 1), (2, 0), (3, 12), (4, 4), (4, SUCCESS)] {
                let mut words = response(tag, 3, MAX);
                words[index] = bad;
                assert!(tag.parse(words).is_err());
            }
        }
    }

    const BOOT: u32 = 1_500_000_000;
    const MAX: u32 = 2_400_000_000;
    const HOT: u32 = 0x8_0008;

    /// Firmware that obeys (or not) and logs the rates it was asked for.
    struct Firmware { bits: Option<u32>, obeys: bool, hz: u32, asked: alloc::vec::Vec<u32> }

    impl Firmware {
        fn new(bits: u32) -> Self { Self { bits: Some(bits), obeys: true, hz: BOOT, asked: Default::default() } }
        fn poll(&mut self, clock: &mut ArmClock) -> Option<ClockChange> {
            clock.poll(|tag| match tag {
                Tag::Throttled => self.bits,
                Tag::SetClockRate { id: ARM_CLOCK, hz } => {
                    self.asked.push(hz);
                    if self.obeys { self.hz = hz; }
                    self.obeys.then_some(hz)
                }
                Tag::MeasuredClockRate(ARM_CLOCK) => Some(self.hz),
                _ => panic!("unexpected {tag:?}"),
            })
        }
    }

    fn arm() -> ArmClock { ArmClock::new(Some(BOOT), Some(MAX)).unwrap() }

    #[test]
    fn arm_clock_needs_two_plausible_rates_and_headroom() {
        for (current, max) in [(None, Some(MAX)), (Some(BOOT), None), (Some(0), Some(MAX)), (Some(BOOT), Some(0)),
            (Some(BOOT), Some(u32::MAX)), (Some(u32::MAX), Some(MAX)), (Some(MAX), Some(MAX)), (Some(MAX), Some(BOOT))]
        {
            assert_eq!(ArmClock::new(current, max), None);
        }
    }

    #[test]
    fn arm_clock_is_raised_once_when_nothing_throttles() {
        // Under-voltage latched before the first poll doesn't count.
        for bits in [0, 0x1_0000, 0xf_0000] {
            let (mut clock, mut fw) = (arm(), Firmware::new(bits));
            assert_eq!(fw.poll(&mut clock), Some(ClockChange {
                asked_hz: MAX, set_hz: Some(MAX), measured_hz: Some(MAX), throttled: Throttled(bits) }));
            for _ in 0..200 { assert_eq!(fw.poll(&mut clock), None); }
            assert_eq!(fw.asked, [MAX]);
        }
    }

    #[test]
    fn arm_clock_is_not_raised_while_throttled_or_unknown() {
        for bits in [Some(1), Some(2), Some(4), Some(8), Some(0xf_000f), None] {
            let (mut clock, mut fw) = (arm(), Firmware::new(0));
            fw.bits = bits;
            for _ in 0..200 { assert_eq!(fw.poll(&mut clock), None); }
            assert!(fw.asked.is_empty());
        }
    }

    #[test]
    fn heat_rolls_back_until_it_stays_clean() {
        let (mut clock, mut fw) = (arm(), Firmware::new(0));
        fw.poll(&mut clock).unwrap();
        fw.bits = Some(HOT);
        assert_eq!(fw.poll(&mut clock).unwrap().measured_hz, Some(BOOT));
        for _ in 0..2 {
            // Every relapse restarts the wait.
            fw.bits = Some(HOT);
            assert_eq!(fw.poll(&mut clock), None);
            fw.bits = Some(HOT & !0xf);
            for _ in 1..ArmClock::RECOVERY_POLLS { assert_eq!(fw.poll(&mut clock), None); }
        }
        assert_eq!(fw.poll(&mut clock).unwrap().asked_hz, MAX);
        assert_eq!(fw.asked, [MAX, BOOT, MAX]);
    }

    #[test]
    fn a_sagging_supply_keeps_the_boot_rate() {
        // Seen live, or only as a newly latched bit.
        for bits in [0x1_0001, 0x1_0000] {
            let (mut clock, mut fw) = (arm(), Firmware::new(0));
            fw.poll(&mut clock).unwrap();
            fw.bits = Some(bits);
            assert_eq!(fw.poll(&mut clock).unwrap().asked_hz, BOOT);
            fw.bits = Some(bits & !0xf);
            for _ in 0..200 { assert_eq!(fw.poll(&mut clock), None); }
            assert_eq!(fw.asked, [MAX, BOOT]);
        }
    }

    #[test]
    fn an_unanswered_raise_is_not_repeated_but_a_rollback_is() {
        let (mut clock, mut fw) = (arm(), Firmware::new(0));
        fw.obeys = false;
        let change = fw.poll(&mut clock).unwrap();
        assert_eq!((change.set_hz, change.measured_hz), (None, Some(BOOT)));
        assert_eq!(fw.poll(&mut clock), None);
        fw.bits = Some(HOT);
        assert_eq!(fw.poll(&mut clock).unwrap().set_hz, None);
        assert_eq!(fw.poll(&mut clock), None);
        fw.obeys = true;
        assert_eq!(fw.poll(&mut clock).unwrap().set_hz, Some(BOOT));
        assert_eq!(fw.poll(&mut clock), None);
        assert_eq!(fw.asked, [MAX, BOOT, BOOT, BOOT]);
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
