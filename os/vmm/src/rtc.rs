//! The MC146818-compatible real-time clock and its battery-backed RAM, at ports `0x70`/`0x71`.
//!
//! The time is the host's, plus whatever the guest set it ahead by. Only that difference is
//! saved, so a restored guest that reads its clock finds the present. The alarm and periodic
//! interrupts are not connected.

use std::sync::Arc;

use crate::guest_mem::RamLayout;
use crate::snapshot::state_fields;
use makepad_os_core::wall_clock::{decode_cmos_rtc, encode_cmos_rtc, CmosRtcRaw, WALL_CLOCK_MAX_VALID_SECS, WALL_CLOCK_MIN_VALID_SECS};

pub const RTC_PORT: u16 = 0x70;
/// Where the ACPI FADT tells the guest to find the century.
pub const CENTURY: u8 = 0x32;

const SECONDS: usize = 0x00;
const HOURS: usize = 0x04;
const DAY: usize = 0x07;
const YEAR: usize = 0x09;
const STATUS_A: usize = 0x0A;
const STATUS_B: usize = 0x0B;
const STATUS_C: usize = 0x0C;
const STATUS_D: usize = 0x0D;
/// Status B: the guest is setting the time, which stands still meanwhile.
const SET: u8 = 1 << 7;
const HOURS_24: u8 = 1 << 1;

/// Seconds since 1970 as the guest's clock should count them: UTC, or local time for a
/// guest that keeps its clock in local time, as Windows does unless told otherwise.
pub type RtcSource = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct CmosRtc {
    source: RtcSource,
    /// The guest's clock minus the source, in wrapping seconds.
    ahead: u64,
    /// The second the time registers show. Reading them one by one crosses no minute.
    shown: u64,
    index: u8,
    ram: [u8; 128],
}

impl CmosRtc {
    pub fn new(source: RtcSource) -> Self {
        let mut ram = [0; 128];
        ram[STATUS_A] = 0x26; // a running 32.768 kHz oscillator
        ram[STATUS_B] = HOURS_24;
        Self { source, ahead: 0, shown: 0, index: 0, ram }
    }

    /// Puts the size of the RAM where a PC's firmware looks for it: below 4 GiB from 16 MiB on
    /// in units of 64 KiB, and above 4 GiB in the same units, as much as three bytes can say.
    pub fn set_memory_size(&mut self, layout: &RamLayout) {
        let low = (layout.low_end.saturating_sub(16 << 20) >> 16) as u16;
        self.ram[0x34..0x36].copy_from_slice(&low.to_le_bytes());
        let high = (layout.high_len >> 16).min(0xFF_FFFF);
        self.ram[0x5B..0x5E].copy_from_slice(&high.to_le_bytes()[..3]);
    }

    pub fn handles_port(port: u16) -> bool {
        port == RTC_PORT || port == RTC_PORT + 1
    }

    fn now(&self) -> u64 {
        (self.source)().wrapping_add(self.ahead)
    }

    fn is_time(at: usize) -> bool {
        matches!(at, SECONDS | 0x02 | HOURS | 0x06..=YEAR) || at == usize::from(CENTURY)
    }

    /// Puts `shown` into the time registers.
    fn latch(&mut self) {
        let secs = self.shown.clamp(WALL_CLOCK_MIN_VALID_SECS, WALL_CLOCK_MAX_VALID_SECS);
        if let Some(t) = encode_cmos_rtc(secs, self.ram[STATUS_B], true) {
            (self.ram[SECONDS], self.ram[0x02], self.ram[HOURS]) = (t.sec, t.min, t.hour);
            self.ram[0x06] = ((secs / 86400 + 4) % 7) as u8 + 1; // 1970 began on a Thursday; Sunday is 1
            (self.ram[DAY], self.ram[0x08], self.ram[YEAR], self.ram[usize::from(CENTURY)]) = (t.day, t.month, t.year, t.century);
        }
    }

    /// Takes the time registers as the new time, once they hold a date.
    fn set_time(&mut self) {
        let ram = &self.ram;
        let raw = CmosRtcRaw {
            sec: ram[SECONDS], min: ram[0x02], hour: ram[HOURS], day: ram[DAY], month: ram[0x08],
            year: ram[YEAR], century: ram[usize::from(CENTURY)], reg_b: ram[STATUS_B],
        };
        if let Some(secs) = decode_cmos_rtc(raw) {
            self.ahead = secs.wrapping_sub((self.source)());
            self.shown = secs;
        }
    }

    fn is_set(&self) -> bool {
        self.ram[STATUS_B] & SET != 0
    }

    pub fn read(&mut self, port: u16) -> u8 {
        if port == RTC_PORT {
            return 0xFF; // write-only
        }
        let at = usize::from(self.index);
        if Self::is_time(at) && !self.is_set() {
            let now = self.now();
            if at == SECONDS || now.wrapping_sub(self.shown) > 1 {
                self.shown = now;
            }
            self.latch();
        }
        match at {
            STATUS_C => 0, // no interrupt pending
            STATUS_D => 0x80, // the battery is good
            _ => self.ram[at],
        }
    }

    pub fn write(&mut self, port: u16, value: u8) {
        if port == RTC_PORT {
            self.index = value & 0x7F; // bit 7 masks NMI, which nothing here raises
            return;
        }
        match usize::from(self.index) {
            STATUS_A => self.ram[STATUS_A] = value & 0x7F,
            STATUS_B => {
                let was_set = self.is_set();
                self.ram[STATUS_B] = value;
                match (was_set, self.is_set()) {
                    (false, true) => {
                        self.shown = self.now();
                        self.latch();
                    }
                    (true, false) => self.set_time(),
                    _ => {}
                }
            }
            STATUS_C | STATUS_D => {}
            at => {
                let time = Self::is_time(at) && !self.is_set();
                if time {
                    self.shown = self.now();
                    self.latch();
                }
                self.ram[at] = value;
                if time {
                    self.set_time();
                }
            }
        }
    }
}

state_fields!(CmosRtc { ahead, shown, index, ram });

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const NOON: u64 = 1_800_014_400; // 2027-01-15 12:00:00 UTC, a Friday

    fn get(rtc: &mut CmosRtc, at: u8) -> u8 {
        rtc.write(RTC_PORT, at);
        rtc.read(RTC_PORT + 1)
    }

    fn put(rtc: &mut CmosRtc, at: u8, value: u8) {
        rtc.write(RTC_PORT, at);
        rtc.write(RTC_PORT + 1, value);
    }

    fn date(rtc: &mut CmosRtc) -> [u8; 8] {
        [0, 2, 4, 6, 7, 8, 9, CENTURY].map(|at| get(rtc, at))
    }

    #[test]
    fn shows_one_instant_and_takes_a_new_time() {
        let host = Arc::new(AtomicU64::new(NOON - 1));
        let source = host.clone();
        let mut rtc = CmosRtc::new(Arc::new(move || source.load(Ordering::Relaxed)));
        assert_eq!((get(&mut rtc, 0x0A) & 0x80, get(&mut rtc, 0x0D)), (0, 0x80));
        assert_eq!(get(&mut rtc, 0), 0x59);
        host.fetch_add(1, Ordering::Relaxed); // noon strikes between two registers
        assert_eq!((get(&mut rtc, 2), get(&mut rtc, 4)), (0x59, 0x11));
        assert_eq!(date(&mut rtc), [0, 0, 0x12, 6, 0x15, 0x01, 0x27, 0x20]);

        // Binary, 12-hour, and a guest that sets the clock ahead.
        put(&mut rtc, 0x0B, SET | 4);
        put(&mut rtc, 4, 0x80 | 3);
        host.fetch_add(7, Ordering::Relaxed);
        assert_eq!(get(&mut rtc, 0), 0, "the time stands still while it is set");
        put(&mut rtc, 0x0B, 4);
        assert_eq!((get(&mut rtc, 0), get(&mut rtc, 2), get(&mut rtc, 4)), (0, 0, 0x83));
        host.fetch_add(60, Ordering::Relaxed);
        assert_eq!((get(&mut rtc, 2), get(&mut rtc, 4)), (1, 0x83));
        put(&mut rtc, 8, 0x77); // no month: the time stays
        assert_eq!(get(&mut rtc, 8), 1);
    }

    #[test]
    fn a_restored_clock_shows_the_present_and_keeps_its_ram() {
        let mut saved = CmosRtc::new(Arc::new(|| NOON));
        put(&mut saved, 4, 0x13); // the guest runs an hour ahead
        put(&mut saved, 0x40, 0xA5);
        let mut restored = CmosRtc::new(Arc::new(|| NOON + 2 * 86400 + 30));
        crate::snapshot::round_trip(&saved, &mut restored);
        assert_eq!(date(&mut restored), [0x30, 0, 0x13, 1, 0x17, 0x01, 0x27, 0x20]);
        assert_eq!(get(&mut restored, 0x40), 0xA5);
    }

    #[test]
    fn more_ram_than_the_registers_can_say_reads_as_the_most_they_can() {
        let mut rtc = CmosRtc::new(Arc::new(|| NOON));
        for (high_len, shown) in [(5 << 30, [0, 0x40, 0x01]), (1 << 40, [0xFF; 3]), (3 << 40, [0xFF; 3])] {
            rtc.set_memory_size(&RamLayout { high_len, ..RamLayout::for_ram_bytes(4 << 30) });
            assert_eq!([0x5B, 0x5C, 0x5D].map(|at| get(&mut rtc, at)), shown, "{high_len:#x}");
        }
    }
}
