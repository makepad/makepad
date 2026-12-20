//! MC146818 index/data port transactions. Hold the selector across a whole snapshot or write.
use super::{inb, outb, RankedKLock};
use makepad_os_core::wall_clock::{decode_cmos_rtc, encode_cmos_rtc, CmosRtcRaw};

const INDEX: u16 = 0x70;
const DATA: u16 = 0x71;
const REG_A: u8 = 0x0a;
const REG_B: u8 = 0x0b;
const REG_D: u8 = 0x0d;
static PORTS: RankedKLock<(), { makepad_os_core::lockdep::rank::IRQ_DEV }> = RankedKLock::new(());

struct Ports {
    saved: u8,
}
impl Ports {
    fn new() -> Self {
        // A write-only selector can float high. The kernel normally leaves NMIs enabled.
        let index = inb(INDEX);
        Self { saved: if index == 0xff { 0 } else { index } }
    }
    fn select(&self, reg: u8) {
        outb(INDEX, (self.saved & 0x80) | reg);
    }
    fn read(&self, reg: u8) -> u8 {
        self.select(reg);
        inb(DATA)
    }
    fn write(&self, reg: u8, value: u8) {
        self.select(reg);
        outb(DATA, value);
    }

    fn ready(&self) -> bool {
        makepad_os_core::safe_hw::poll_bounded(
            super::time::monotonic_ns, 10_000_000, 20_000,
            || Ok((self.read(REG_A) & 0x80 == 0).then_some(())),
            || {
                crate::mm::vmm::service_shootdown_if_pending();
                core::hint::spin_loop();
            },
        ).is_ok()
    }

    fn sample(&self, century: u8) -> CmosRtcRaw {
        CmosRtcRaw {
            sec: self.read(0),
            min: self.read(2),
            hour: self.read(4),
            day: self.read(7),
            month: self.read(8),
            year: self.read(9),
            century: if century == 0 { 0 } else { self.read(century) },
            reg_b: self.read(REG_B),
        }
    }
}
impl Drop for Ports {
    fn drop(&mut self) {
        outb(INDEX, self.saved);
    }
}

pub fn read_utc_secs(century_reg: u8) -> Option<u64> {
    let _guard = PORTS.lock();
    let ports = Ports::new();
    if ports.read(REG_D) & 0x80 == 0 {
        return None;
    }
    let mut previous = None;
    for _ in 0..8 {
        if !ports.ready() {
            return None;
        }
        let sample = ports.sample(century_reg);
        if ports.read(REG_A) & 0x80 != 0 {
            previous = None;
            continue;
        }
        if previous == Some(sample) {
            return decode_cmos_rtc(sample);
        }
        previous = Some(sample);
    }
    None
}

pub fn writable() -> bool {
    let _guard = PORTS.lock();
    Ports::new().read(REG_B) != 0xff
}

pub fn write_utc_secs(century_reg: u8, unix_secs: u64) -> bool {
    let _guard = PORTS.lock();
    let ports = Ports::new();
    let b = ports.read(REG_B);
    if b == 0xff || !ports.ready() {
        return false;
    }
    let Some(raw) = encode_cmos_rtc(unix_secs, b, century_reg != 0) else { return false };
    ports.write(REG_B, b | 0x80);
    for (reg, value) in [(0, raw.sec), (2, raw.min), (4, raw.hour), (7, raw.day), (8, raw.month), (9, raw.year)] {
        ports.write(reg, value);
    }
    if century_reg != 0 {
        ports.write(century_reg, raw.century);
    }
    ports.write(REG_B, b & !0x80);
    true
}
