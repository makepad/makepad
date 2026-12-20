//! Primary PMU boot scratchpad on the application processor's Gen3 SPMI queue.
use crate::adt::{self, Node};
use makepad_os_core::dtb::DtbMemRegion as Region;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PmuSpec {
    pub spmi: Region,
    pub sid: u8,
    pub leg_scrpad: u16,
    pub fault_log: Option<(u16, u8)>,
    hw_name: [u8; 16],
    hw_name_len: u8,
}

impl PmuSpec {
    pub fn hw_name(&self) -> &str {
        if self.hw_name_len == 0 { return "pmu"; }
        core::str::from_utf8(&self.hw_name[..usize::from(self.hw_name_len)]).unwrap_or("pmu")
    }
}

fn compatible(node: Node, token: &[u8]) -> bool {
    node.prop("compatible").is_some_and(|v| v.split(|b| *b == 0).any(|s| s == token))
}

fn le_u32(value: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(value.try_into().ok()?))
}

pub fn parse_adt(root: Node, io: Node) -> Option<PmuSpec> {
    if !adt::enabled(io) { return None; }
    let mut primary = None;
    io.children(1, |ctrl| {
        if !adt::enabled(ctrl) || !compatible(ctrl, b"aapl,spmi")
            || ctrl.prop("gen").and_then(le_u32) != Some(3) { return true; }
        let walked = ctrl.children(2, |dev| {
            if adt::enabled(dev) && compatible(dev, b"pmu,spmi")
                && dev.prop("is-primary").and_then(le_u32) == Some(1) {
                primary = Some((ctrl, dev));
                return false;
            }
            true
        });
        walked.is_some() && primary.is_none()
    })?;
    let (ctrl, dev) = primary?;
    let sid = le_u32(dev.prop("reg")?.get(..4)?)?;
    let leg = le_u32(dev.prop("info-leg_scrpad")?)?;
    let spmi = adt::translate_reg(root, io, ctrl, 0, false)?;
    if sid > 15 || leg > 0xfffc || spmi.base == 0 || spmi.base & 3 != 0 || spmi.size < 0x10 {
        return None;
    }
    // Reject contradictory metadata before opening a queue for this device.
    let writable = leg + 1..=leg + 3;
    if writable.contains(&0xf80f) { return None; }
    let fault_log = match dev.prop("info-fault_log") {
        None => None,
        Some(v) => {
            if v.len() != 8 { return None; }
            let addr = le_u32(&v[..4])?;
            let declared_len = le_u32(&v[4..])?;
            let len = declared_len.min(16);
            if len == 0 || addr > 0x1_0000 - len { return None; }
            if addr <= *writable.end() && addr.saturating_add(declared_len) > *writable.start() {
                return None;
            }
            Some((addr as u16, len as u8))
        }
    };
    let mut spec = PmuSpec {
        spmi, sid: sid as u8, leg_scrpad: leg as u16, fault_log, hw_name: [0; 16], hw_name_len: 0,
    };
    if let Some(raw) = dev.prop("hw-name") {
        if let Some(nul) = raw.iter().position(|&b| b == 0) {
            for (&b, dest) in raw[..nul].iter().zip(&mut spec.hw_name) {
                *dest = if (0x20..=0x7e).contains(&b) { b } else { b'?' };
                spec.hw_name_len += 1;
            }
        }
    }
    Some(spec)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub struct BootRegs {
    pub boot_debug: u8,
    pub boot_stage: u8,
    pub error_counts: u8,
    pub error_stage: u8,
}

impl BootRegs {
    pub const fn from_le_word(w: u32) -> Self {
        let [boot_debug, boot_stage, error_counts, error_stage] = w.to_le_bytes();
        Self { boot_debug, boot_stage, error_counts, error_stage }
    }
    pub const fn to_le_word(self) -> u32 {
        u32::from_le_bytes([self.boot_debug, self.boot_stage, self.error_counts, self.error_stage])
    }
    pub const fn fail_count(self) -> u8 { self.error_counts & 0x0f }
    pub const fn panic_count(self) -> u8 { self.error_counts >> 4 }
    pub const fn is_clear(self) -> bool {
        self.boot_stage == 0 && self.error_counts == 0 && self.error_stage == 0
    }
    pub const fn verified_clear_from(self, before: Self) -> bool {
        self.boot_debug == before.boot_debug && self.is_clear()
    }
}

#[derive(Default, Clone, Copy)]
pub struct PmuStatus {
    pub attempted: bool,
    pub before: Option<BootRegs>,
    pub after: Option<BootRegs>,
    pub spmi_err: bool,
    pub wdt_panic_flag: Option<bool>,
}

pub const fn encode_pmu_status(spec: Option<PmuSpec>, ro_only: bool, status: PmuStatus) -> u32 {
    let device = match spec {
        Some(s) => ((s.leg_scrpad as u32) << 16) | (1 << 4) | ((s.sid & 15) as u32),
        None => 0,
    };
    let verification = match (ro_only, status.before, status.after) {
        (false, Some(b), Some(a)) if a.verified_clear_from(b) => 1 << 8,
        (false, Some(_), Some(_)) => 1 << 10,
        _ => 0,
    };
    device | verification | ((ro_only as u32) << 5) | ((status.attempted as u32) << 6)
        | ((status.before.is_some() as u32) << 7) | ((status.spmi_err as u32) << 9)
        | ((status.wdt_panic_flag.is_some() as u32) << 11)
        | ((matches!(status.wdt_panic_flag, Some(true)) as u32) << 12)
}

const SPMI_STATUS: u32 = 0x00;
const SPMI_CMD: u32 = 0x04;
const SPMI_RSP: u32 = 0x08;
const SPMI_TX_EMPTY: u32 = 1 << 8;
const SPMI_TX_FULL: u32 = 1 << 9;
const SPMI_RX_EMPTY: u32 = 1 << 24;
const SPMI_RX_FULL: u32 = 1 << 25;
const SPMI_CMD_FINAL: u32 = 1 << 15;
const SPMI_OP_EXT_READL: u32 = 0x38;
#[cfg(any(test, feature = "host-test", not(feature = "pmu-ro-only")))]
const SPMI_OP_EXT_WRITEL: u32 = 0x30;

pub const fn pack_cmd_hdr(op: u32, sid: u8, saddr: u16, len: u8) -> u32 {
    debug_assert!(sid <= 0x0f && len >= 1 && len <= 8);
    ((saddr as u32) << 16) | SPMI_CMD_FINAL | (((sid & 15) as u32) << 8)
        | op | ((len - 1) as u32 & 7)
}

pub const fn read_ack_ok(hdr: u32, rsp_hdr: u32, len: u8) -> bool {
    if len < 1 || len > 8 { return false; }
    let expected_ack = (1u32 << len) - 1;
    ((rsp_hdr ^ hdr) & 0x0fff) == 0 && ((rsp_hdr >> 16) & 0xff) == expected_ack
}

#[cfg(any(test, feature = "host-test", not(feature = "pmu-ro-only")))]
pub const fn write_ack_ok(hdr: u32, rsp_hdr: u32) -> bool {
    ((rsp_hdr ^ hdr) & 0x0fff) == 0 && rsp_hdr & SPMI_CMD_FINAL != 0
}

pub trait SpmiIo {
    fn read(&mut self, off: u32) -> Result<u32, &'static str>;
    fn write(&mut self, off: u32, val: u32) -> Result<(), &'static str>;
    fn wait_ticks(&mut self, off: u32, mask: u32, value: u32, ticks: u64, err: &'static str)
        -> Result<u32, &'static str>;
    fn timeout_ticks(&self) -> u64;
}

fn preflight_tx(io: &mut impl SpmiIo) -> Result<(), &'static str> {
    if matches!(io.read(SPMI_STATUS)?, 0 | u32::MAX) { return Err("SPMI status invalid"); }
    for _ in 0..64 {
        if io.read(SPMI_STATUS)? & SPMI_RX_EMPTY != 0 { break; }
        io.read(SPMI_RSP)?;
    }
    if io.read(SPMI_STATUS)? & SPMI_RX_EMPTY == 0 { return Err("SPMI RX drain failed"); }
    io.wait_ticks(SPMI_STATUS, SPMI_TX_FULL, 0, io.timeout_ticks(), "SPMI TX full")?;
    Ok(())
}

fn ext_readl_word(io: &mut impl SpmiIo, sid: u8, saddr: u16, len: u8) -> Result<u32, &'static str> {
    debug_assert!((1..=4).contains(&len));
    preflight_tx(io)?;
    let hdr = pack_cmd_hdr(SPMI_OP_EXT_READL, sid, saddr, len);
    io.write(SPMI_CMD, hdr)?;
    io.wait_ticks(SPMI_STATUS, SPMI_RX_EMPTY, 0, io.timeout_ticks(), "SPMI RX hdr timeout")?;
    if !read_ack_ok(hdr, io.read(SPMI_RSP)?, len) { return Err("SPMI read ACK/hdr mismatch"); }
    io.wait_ticks(SPMI_STATUS, SPMI_RX_EMPTY, 0, io.timeout_ticks(), "SPMI RX data timeout")?;
    io.read(SPMI_RSP)
}

pub fn read_boot_regs_io(io: &mut impl SpmiIo, spec: PmuSpec) -> Result<BootRegs, &'static str> {
    ext_readl_word(io, spec.sid, spec.leg_scrpad, 4).map(BootRegs::from_le_word)
}

#[cfg(any(test, feature = "host-test", not(feature = "pmu-ro-only")))]
fn ext_writel_byte(io: &mut impl SpmiIo, sid: u8, saddr: u16, val: u8) -> Result<(), &'static str> {
    preflight_tx(io)?;
    let hdr = pack_cmd_hdr(SPMI_OP_EXT_WRITEL, sid, saddr, 1);
    io.write(SPMI_CMD, hdr)?;
    io.wait_ticks(SPMI_STATUS, SPMI_TX_FULL, 0, io.timeout_ticks(), "SPMI TX payload full")?;
    io.write(SPMI_CMD, u32::from(val))?;
    io.wait_ticks(SPMI_STATUS, SPMI_RX_EMPTY, 0, io.timeout_ticks(), "SPMI write RX timeout")?;
    if !write_ack_ok(hdr, io.read(SPMI_RSP)?) { return Err("SPMI write ACK/hdr mismatch"); }
    Ok(())
}

#[cfg(any(test, feature = "host-test", not(feature = "pmu-ro-only")))]
pub fn clear_boot_state_io(io: &mut impl SpmiIo, spec: PmuSpec) -> Result<(BootRegs, BootRegs), &'static str> {
    let initial = read_boot_regs_io(io, spec);
    #[cfg(target_os = "none")]
    hw::record_initial(initial.ok());
    let before = initial?;
    for off in [1u16, 2, 3] {
        ext_writel_byte(io, spec.sid, spec.leg_scrpad + off, 0)?;
    }
    Ok((before, read_boot_regs_io(io, spec)?))
}

pub fn read_fault_log_io(io: &mut impl SpmiIo, spec: PmuSpec, out: &mut [u8; 16]) -> Option<usize> {
    let (base, len) = spec.fault_log?;
    let total = usize::from(len).min(out.len());
    let mut offset = 0;
    while offset < total {
        let chunk = (total - offset).min(4);
        let addr = (u32::from(base) + offset as u32) as u16;
        let word = ext_readl_word(io, spec.sid, addr, chunk as u8).ok()?;
        out[offset..offset + chunk].copy_from_slice(&word.to_le_bytes()[..chunk]);
        offset += chunk;
    }
    Some(total)
}

#[cfg(target_os = "none")]
pub use hw::PmuBoot;
#[cfg(target_os = "none")]
mod hw {
    use super::*;
    use crate::dart_hw::Registers;
    use makepad_os_apple_core::apple_boot_args::AppleBootArgs;

    impl SpmiIo for Registers {
        fn read(&mut self, off: u32) -> Result<u32, &'static str> { Registers::read(*self, off) }
        fn write(&mut self, off: u32, val: u32) -> Result<(), &'static str> { Registers::write(*self, off, val) }
        fn wait_ticks(&mut self, off: u32, mask: u32, value: u32, ticks: u64, err: &'static str)
            -> Result<u32, &'static str> { Registers::wait_ticks(*self, off, mask, value, ticks, err) }
        fn timeout_ticks(&self) -> u64 { crate::timer_freq() / 50 }
    }

    // The string error contract cannot carry the initial sample after a later FIFO error.
    // Keep it for the boot CPU's SOCD report without repeating a PMU transaction.
    #[cfg(not(feature = "pmu-ro-only"))]
    static INITIAL: crate::Racy<Option<BootRegs>> = crate::Racy(core::cell::UnsafeCell::new(None));
    #[cfg(not(feature = "pmu-ro-only"))]
    pub(super) fn record_initial(sample: Option<BootRegs>) {
        // SAFETY: single boot CPU with interrupts masked.
        unsafe { *INITIAL.0.get() = sample };
    }

    #[derive(Clone, Copy)]
    pub struct PmuBoot {
        regs: Registers,
        spec: PmuSpec,
    }
    impl PmuBoot {
        pub fn open(spec: PmuSpec, args: Option<&AppleBootArgs>) -> Option<Self> {
            Some(Self { regs: Registers::map(spec.spmi, 0x10, args).ok()?, spec })
        }
        pub fn spec(&self) -> PmuSpec { self.spec }
        pub fn read_boot_regs(&self) -> Result<BootRegs, &'static str> {
            let mut io = self.regs;
            read_boot_regs_io(&mut io, self.spec)
        }
        #[cfg(not(feature = "pmu-ro-only"))]
        pub fn clear_boot_state(&self) -> Result<(BootRegs, BootRegs), &'static str> {
            let mut io = self.regs;
            clear_boot_state_io(&mut io, self.spec)
        }
        #[cfg(not(feature = "pmu-ro-only"))]
        pub(crate) fn initial_sample(&self) -> Option<BootRegs> {
            // SAFETY: the boot CPU reads this immediately after clear_boot_state returns.
            unsafe { *INITIAL.0.get() }
        }
        pub fn read_fault_log(&self, out: &mut [u8; 16]) -> Option<usize> {
            let mut io = self.regs;
            read_fault_log_io(&mut io, self.spec, out)
        }
    }
}

const _: () = {
    assert!(SPMI_TX_EMPTY | SPMI_TX_FULL == 0x300);
    assert!(SPMI_RX_EMPTY | SPMI_RX_FULL == 0x0300_0000);
    let read = pack_cmd_hdr(SPMI_OP_EXT_READL, 14, 0xf800, 4);
    assert!(read == 0xf800_8e3b);
    assert!(read_ack_ok(read, 0x000f_8e3b, 4) && read_ack_ok(read, 0x000f_0e3b, 4));
    assert!(!read_ack_ok(read, 0x0007_8e3b, 4) && !read_ack_ok(read, 0x000f_8d3b, 4));
    #[cfg(any(test, feature = "host-test", not(feature = "pmu-ro-only")))]
    {
        let w = pack_cmd_hdr(SPMI_OP_EXT_WRITEL, 14, 0xf801, 1);
        assert!(w == 0xf801_8e30 && write_ack_ok(w, 0x8e30));
        assert!(pack_cmd_hdr(SPMI_OP_EXT_WRITEL, 14, 0xf802, 1) == 0xf802_8e30);
        assert!(pack_cmd_hdr(SPMI_OP_EXT_WRITEL, 14, 0xf803, 1) == 0xf803_8e30);
        assert!(!write_ack_ok(w, 0x0e30) && !write_ack_ok(w, 0x8e31));
    }
    let b = BootRegs::from_le_word(0xe325_3011);
    let a = BootRegs::from_le_word(0x11);
    assert!(b.to_le_word() == 0xe325_3011 && b.fail_count() == 5 && b.panic_count() == 2);
    assert!(a.verified_clear_from(b) && !b.is_clear());
    let status = PmuStatus { attempted: true, before: Some(b), after: Some(a), spmi_err: false, wdt_panic_flag: Some(true) };
    assert!(encode_pmu_status(None, false, status) == 0x19c0);
    assert!(encode_pmu_status(None, true, status) == 0x18e0);
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn spec() -> PmuSpec {
        PmuSpec {
            spmi: Region { base: 0x3_8871_4000, size: 0x4000 }, sid: 14, leg_scrpad: 0xf800,
            fault_log: Some((0x1000, 9)), hw_name: [0; 16], hw_name_len: 0,
        }
    }

    #[test]
    fn pack_ext_readl_t8132() {
        assert_eq!(pack_cmd_hdr(0x38, 0x0e, 0xf800, 4), 0xf800_8e3b);
    }

    #[test]
    fn pack_ext_writel_t8132() {
        for (addr, hdr) in [(0xf801, 0xf801_8e30), (0xf802, 0xf802_8e30), (0xf803, 0xf803_8e30)] {
            assert_eq!(pack_cmd_hdr(0x30, 0x0e, addr, 1), hdr);
        }
    }

    #[test]
    fn boot_regs_decode() {
        let b = BootRegs::from_le_word(0xe325_3011);
        assert_eq!((b.boot_debug, b.boot_stage, b.fail_count(), b.panic_count(), b.error_stage),
            (0x11, 0x30, 5, 2, 0xe3));
        assert_eq!(b.to_le_word(), 0xe325_3011);
        assert!(!b.is_clear());
        let a = BootRegs::from_le_word(0x11);
        assert!(a.is_clear() && a.verified_clear_from(b));
        assert!(!BootRegs::from_le_word(0x10).verified_clear_from(b));
    }

    #[test]
    fn read_ack_check() {
        let hdr = 0xf800_8e3b;
        for rsp in [0x000f_8e3b, 0x000f_0e3b] { assert!(read_ack_ok(hdr, rsp, 4)); }
        for rsp in [0x0007_8e3b, 0x000f_8d3b, 0x000f_8e3a, 0x000f_8e33] {
            assert!(!read_ack_ok(hdr, rsp, 4));
        }
        for len in [0, 3, 9] { assert!(!read_ack_ok(hdr, 0x000f_8e3b, len)); }
    }

    #[test]
    fn write_ack_check() {
        assert!(write_ack_ok(0xf801_8e30, 0x0000_8e30));
        assert!(!write_ack_ok(0xf801_8e30, 0x0000_0e30));
        assert!(!write_ack_ok(0xf801_8e30, 0x0000_8e31));
    }

    #[test]
    fn pmu_status_words() {
        let s = Some(spec());
        let b = BootRegs::from_le_word(u32::MAX);
        let a = BootRegs::from_le_word(0xff);
        let mut status = PmuStatus::default();
        assert_eq!(encode_pmu_status(None, false, status), 0);
        assert_eq!(encode_pmu_status(s, true, status), 0xf800_003e);
        status.attempted = true;
        status.before = Some(b);
        status.wdt_panic_flag = Some(false);
        assert_eq!(encode_pmu_status(s, true, status), 0xf800_08fe);
        status.spmi_err = true;
        status.wdt_panic_flag = Some(true);
        assert_eq!(encode_pmu_status(s, false, status), 0xf800_1ade);
        status.after = Some(a);
        // A later optional fault-log transaction can fail even after verified readback.
        assert_eq!(encode_pmu_status(s, false, status), 0xf800_1bde);
        status.after = Some(b);
        status.spmi_err = false;
        assert_eq!(encode_pmu_status(s, false, status), 0xf800_1cde);
    }

    // Treat CMD words as wire traffic. A write command has a second payload word;
    // a read response has a second data word. RSP reads pop the queue.
    struct Mock {
        regs: [u8; 4],
        rx: VecDeque<u32>,
        tx: Vec<u32>,
        pending_write: Option<u32>,
        waits: Vec<(u32, &'static str)>,
        forced_status: Option<u32>,
        partial_read_ack: bool,
        nack_write: bool,
        sticky_stage: bool,
        timeout: Option<&'static str>,
    }

    impl Mock {
        fn new() -> Self {
            Self {
                regs: [0x11, 0x30, 0x25, 0xe3], rx: VecDeque::new(), tx: Vec::new(), pending_write: None,
                waits: Vec::new(), forced_status: None, partial_read_ack: false, nack_write: false,
                sticky_stage: false, timeout: None,
            }
        }
        fn status(&self) -> u32 {
            self.forced_status.unwrap_or(SPMI_TX_EMPTY | if self.rx.is_empty() { SPMI_RX_EMPTY } else { 0 })
        }
        fn read_byte(&self, addr: u16) -> u8 {
            match addr {
                0xf800..=0xf803 => self.regs[usize::from(addr - 0xf800)],
                _ => addr as u8,
            }
        }
    }

    impl SpmiIo for Mock {
        fn read(&mut self, off: u32) -> Result<u32, &'static str> {
            match off {
                SPMI_STATUS => Ok(self.status()),
                SPMI_RSP => self.rx.pop_front().ok_or("mock empty RX FIFO"),
                _ => panic!("unexpected MMIO read at {off:#x}"),
            }
        }
        fn write(&mut self, off: u32, word: u32) -> Result<(), &'static str> {
            assert_eq!(off, SPMI_CMD);
            self.tx.push(word);
            if let Some(hdr) = self.pending_write.take() {
                let addr = (hdr >> 16) as u16;
                assert!((0xf801..=0xf803).contains(&addr), "write outside boot fields");
                assert_eq!(word, 0, "unexpected write payload");
                if !self.nack_write && !(self.sticky_stage && addr == 0xf801) {
                    self.regs[usize::from(addr - 0xf800)] = word as u8;
                }
                let ack = if self.nack_write { 0 } else { 0x8000 };
                self.rx.push_back((hdr & 0x0fff) | ack);
            } else {
                assert!(self.rx.is_empty(), "new command before RX drained");
                assert_eq!(word & 0x8f00, 0x8e00, "FINAL and SID");
                let len = (word & 7) + 1;
                match word & 0xf8 {
                    0x38 => {
                        let ack = if self.partial_read_ack { 7 } else { (1 << len) - 1 };
                        self.rx.push_back((word & 0x0fff) | (ack << 16));
                        let mut bytes = [0; 4];
                        for i in 0..len {
                            bytes[i as usize] = self.read_byte(((word >> 16) + i) as u16);
                        }
                        self.rx.push_back(u32::from_le_bytes(bytes));
                    }
                    0x30 => { assert_eq!(len, 1); self.pending_write = Some(word); }
                    _ => panic!("unexpected SPMI opcode in {word:#x}"),
                }
            }
            Ok(())
        }
        fn wait_ticks(&mut self, off: u32, mask: u32, value: u32, ticks: u64, err: &'static str)
            -> Result<u32, &'static str> {
            assert_eq!((off, value, ticks), (SPMI_STATUS, 0, self.timeout_ticks()));
            self.waits.push((mask, err));
            if self.timeout == Some(err) || self.status() & mask != value { return Err(err); }
            Ok(self.status())
        }
        fn timeout_ticks(&self) -> u64 { 480_000 }
    }

    #[test]
    fn mock_spmi_clear_preserves_dbg_and_clears_1_2_3() {
        let mut io = Mock::new();
        let (b, a) = clear_boot_state_io(&mut io, spec()).unwrap();
        assert_eq!(b.to_le_word(), 0xe325_3011);
        assert_eq!(a.to_le_word(), 0x11);
        assert!(a.verified_clear_from(b));
        assert_eq!(io.tx, [0xf800_8e3b, 0xf801_8e30, 0, 0xf802_8e30, 0, 0xf803_8e30, 0, 0xf800_8e3b]);
        let read = [(SPMI_TX_FULL, "SPMI TX full"), (SPMI_RX_EMPTY, "SPMI RX hdr timeout"),
            (SPMI_RX_EMPTY, "SPMI RX data timeout")];
        let write = [(SPMI_TX_FULL, "SPMI TX full"), (SPMI_TX_FULL, "SPMI TX payload full"),
            (SPMI_RX_EMPTY, "SPMI write RX timeout")];
        assert_eq!(io.waits, [read, write, write, write, read].concat());
        assert!(io.rx.is_empty() && io.pending_write.is_none());
    }

    #[test]
    fn mock_spmi_read_ack_failure_aborts_before_any_write() {
        let mut io = Mock::new();
        io.partial_read_ack = true;
        assert_eq!(clear_boot_state_io(&mut io, spec()), Err("SPMI read ACK/hdr mismatch"));
        assert_eq!(io.tx, [0xf800_8e3b]);
        for invalid in [0, u32::MAX] {
            let mut io = Mock::new();
            io.forced_status = Some(invalid);
            assert_eq!(clear_boot_state_io(&mut io, spec()), Err("SPMI status invalid"));
            assert!(io.tx.is_empty());
        }
        let mut io = Mock::new();
        io.rx.resize(65, 0xdead_beef);
        assert_eq!(clear_boot_state_io(&mut io, spec()), Err("SPMI RX drain failed"));
        assert_eq!(io.rx.len(), 1);
        assert!(io.tx.is_empty());
        for timeout in ["SPMI TX full", "SPMI RX hdr timeout", "SPMI RX data timeout"] {
            let mut io = Mock::new();
            io.timeout = Some(timeout);
            assert_eq!(clear_boot_state_io(&mut io, spec()), Err(timeout));
            assert!(io.tx.iter().all(|&hdr| hdr == 0xf800_8e3b));
        }
    }

    #[test]
    fn mock_spmi_write_ack_failure_returns_err() {
        let mut io = Mock::new();
        io.nack_write = true;
        assert_eq!(clear_boot_state_io(&mut io, spec()), Err("SPMI write ACK/hdr mismatch"));
        assert_eq!(io.tx, [0xf800_8e3b, 0xf801_8e30, 0]);
        for timeout in ["SPMI TX payload full", "SPMI write RX timeout"] {
            let mut io = Mock::new();
            io.timeout = Some(timeout);
            assert_eq!(clear_boot_state_io(&mut io, spec()), Err(timeout));
            assert!(io.tx.starts_with(&[0xf800_8e3b, 0xf801_8e30]) && io.tx.len() <= 3);
        }
    }

    #[test]
    fn mock_spmi_readback_mismatch_surfaces_before_and_after() {
        let mut io = Mock::new();
        io.sticky_stage = true;
        let (b, a) = clear_boot_state_io(&mut io, spec()).unwrap();
        assert_eq!((b.to_le_word(), a.to_le_word()), (0xe325_3011, 0x3011));
        assert!(!a.verified_clear_from(b));
    }

    #[test]
    fn mock_spmi_rx_stale_drain_and_fault_log_9bytes() {
        let mut io = Mock::new();
        io.rx.extend([0xdead_beef, 0xcafe_cafe]);
        let mut out = [0xaa; 16];
        assert_eq!(read_fault_log_io(&mut io, spec(), &mut out), Some(9));
        assert_eq!(&out[..9], &[0, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&out[9..], &[0xaa; 7]);
        assert_eq!(io.tx, [0x1000_8e3b, 0x1004_8e3b, 0x1008_8e38]);
        io.tx.clear();
        let mut s = spec();
        s.fault_log = Some((0xfff8, 8));
        assert_eq!(read_fault_log_io(&mut io, s, &mut out), Some(8));
        assert_eq!(&out[..8], &[0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd, 0xfe, 0xff]);
        assert_eq!(io.tx, [0xfff8_8e3b, 0xfffc_8e3b]);
        io.partial_read_ack = true;
        assert_eq!(read_fault_log_io(&mut io, s, &mut out), None);
    }

    fn node(name: &str, props: &[(&str, &[u8])], children: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend(((props.len() + 1) as u32).to_le_bytes());
        bytes.extend((children.len() as u32).to_le_bytes());
        let name = [name.as_bytes(), &[0]].concat();
        for (key, value) in [("name", name.as_slice())].iter().chain(props) {
            let mut field = [0; 32];
            field[..key.len()].copy_from_slice(key.as_bytes());
            bytes.extend(field);
            bytes.extend((value.len() as u32).to_le_bytes());
            bytes.extend(*value);
            bytes.resize(bytes.len().next_multiple_of(4), 0);
        }
        for child in children { bytes.extend(child); }
        bytes
    }

    struct Tree<'a> {
        ranges: Option<&'a [u8]>,
        gen: u32,
        sid: u32,
        leg: u32,
        fault: Option<&'a [u8]>,
        name: &'a [u8],
        io_status: &'a [u8],
        ctrl_status: &'a [u8],
        dev_status: &'a [u8],
    }

    impl Tree<'_> {
        fn build(&self) -> Vec<u8> {
            let spmi = [0x1_8871_4000u64.to_le_bytes(), 0x4000u64.to_le_bytes()].concat();
            let sid = [self.sid.to_le_bytes(), 3u32.to_le_bytes()].concat();
            let leg = self.leg.to_le_bytes();
            let primary = 1u32.to_le_bytes();
            let mut props: Vec<(&str, &[u8])> = vec![
                ("compatible", b"pmu,abbey\0pmu,spmi\0"), ("reg", &sid), ("info-leg_scrpad", &leg),
                ("status", self.dev_status),
            ];
            if let Some(fault) = self.fault { props.push(("info-fault_log", fault)); }
            let aux = node("pmu-aux", &props, &[]);
            props.push(("is-primary", &primary));
            props.push(("hw-name", self.name));
            let dev = node("pmu-main", &props, &[]);
            let gen = self.gen.to_le_bytes();
            let ctrl_props: &[(&str, &[u8])] = &[
                ("reg", &spmi), ("gen", &gen), ("compatible", b"other\0aapl,spmi\0"), ("status", self.ctrl_status),
            ];
            let secondary = node("nub-spmi1", ctrl_props, &[aux]);
            let main = node("nub-spmi0", ctrl_props, &[dev]);
            let mut io_props = vec![("status", self.io_status)];
            if let Some(ranges) = self.ranges { io_props.push(("ranges", ranges)); }
            node("device-tree", &[], &[node("arm-io", &io_props, &[secondary, main])])
        }
        fn parse(&self) -> Option<PmuSpec> {
            let bytes = self.build();
            let root = adt::root(&bytes);
            parse_adt(root, root.child("arm-io", 0)?)
        }
    }

    #[test]
    fn parse_adt_synthetic_t8132_shape() {
        let ranges = [0u64.to_le_bytes(), 0x2_0000_0000u64.to_le_bytes(), 0x3_a000_0000u64.to_le_bytes()].concat();
        let tree = Tree {
            ranges: Some(&ranges), gen: 3, sid: 14, leg: 0xf800, fault: Some(&[0, 0x10, 0, 0, 9, 0, 0, 0]),
            name: b"ab\x01\xffy\0", io_status: b"okay\0", ctrl_status: b"ok\0", dev_status: b"okay\0",
        };
        let s = tree.parse().unwrap();
        assert_eq!((s.spmi, s.sid, s.leg_scrpad, s.fault_log), (spec().spmi, 14, 0xf800, Some((0x1000, 9))));
        assert_eq!(s.hw_name(), "ab??y");
        assert!(Tree { ranges: None, ..tree }.parse().is_none());
        assert_eq!(Tree { ranges: Some(&[]), ..tree }.parse().unwrap().spmi.base, 0x1_8871_4000);
        assert!(Tree { gen: 2, ..tree }.parse().is_none());
        assert!(Tree { sid: 0x10, ..tree }.parse().is_none());
        assert!(Tree { leg: 0xfffd, ..tree }.parse().is_none());
        for malformed in [&[0; 4][..], &[0; 12], &[0; 8], &[0xff, 0xff, 0, 0, 2, 0, 0, 0]] {
            assert!(Tree { fault: Some(malformed), ..tree }.parse().is_none());
        }
        assert_eq!(Tree { fault: None, ..tree }.parse().unwrap().fault_log, None);
        let capped = [0xf0, 0xff, 0, 0, 32, 0, 0, 0];
        assert_eq!(Tree { fault: Some(&capped), ..tree }.parse().unwrap().fault_log, Some((0xfff0, 16)));
        assert!(Tree { leg: 0xf80e, ..tree }.parse().is_none());
        assert!(Tree { leg: 0x1000, ..tree }.parse().is_none());
        assert_eq!(Tree { name: b"\0", ..tree }.parse().unwrap().hw_name(), "pmu");
        assert_eq!(Tree { name: b"0123456789abcdefgh\0", ..tree }.parse().unwrap().hw_name(), "0123456789abcdef");
        assert!(Tree { dev_status: b"disabled\0", ..tree }.parse().is_none());
        assert!(Tree { ctrl_status: b"disabled\0", ..tree }.parse().is_none());
        assert!(Tree { io_status: b"disabled\0", ..tree }.parse().is_none());
    }
}
