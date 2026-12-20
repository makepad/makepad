//! Legacy watchdog channels and the ADT-described v2 AP watchdog deadline and configuration.
use crate::{adt, arch, dart_hw::{self, Registers}, reach, AppleBootArgs, Region};
/// `/arm-io/wdt` on T8132 when the live ADT does not name one.
pub const T8132_WDT_FALLBACK: u64 = 0x3_882b_0000;
pub const CTL_OFFSETS: [usize; 3] = [0x0C, 0x1C, 0x2C];

#[derive(Clone, Copy, Default)]
pub struct Disarm {
    pub before: [u32; 3],
    pub after: [u32; 3],
}

pub const CTL_ARM_MASK: u32 = 5;
pub const AP_CFG_CLEAR_MASK: u32 = 0xffff_ff00;

#[derive(Clone, Copy)]
pub struct NodeSpec {
    pub reg0: Region, pub wdt_version: u32,
    pub ap_deadline: Option<Region>, pub ap_config: Option<Region>,
}
#[derive(Clone, Copy)]
pub struct ApRegSample { pub before: u32, pub after: u32, pub ok: bool, pub err: bool }
impl Default for ApRegSample {
    fn default() -> Self { Self { before: u32::MAX, after: u32::MAX, ok: false, err: false } }
}
#[derive(Clone, Copy, Default)]
pub struct NodeOutcome {
    pub wdt_version: u32, pub legacy: Disarm, pub legacy_ok: bool,
    pub ap_deadline: ApRegSample, pub ap_config: ApRegSample,
}
impl NodeOutcome {
    pub const fn ok(&self) -> bool {
        self.legacy_ok && (self.wdt_version < 2 || (self.ap_deadline.ok && self.ap_config.ok))
    }
}
#[derive(Clone, Copy)]
pub struct DisarmReport {
    pub primary: NodeOutcome, pub found: u8, pub all_ok: bool, pub used_fallback: bool,
}
impl Default for DisarmReport {
    fn default() -> Self { Self { primary: NodeOutcome::default(), found: 0, all_ok: true, used_fallback: false } }
}
impl DisarmReport {
    pub fn record_adt(&mut self, name: &str, outcome: NodeOutcome) {
        if self.found == 0 || matches!(name, "wdt" | "wdt0") { self.primary = outcome; }
        self.found = self.found.saturating_add(1);
        self.all_ok &= outcome.ok();
    }
    pub fn record_fallback(&mut self, outcome: NodeOutcome) {
        self.used_fallback = true;
        self.primary = outcome;
    }
    pub const fn ap_wdt_ok(&self) -> bool { self.found != 0 && self.all_ok && !self.used_fallback }
    pub const fn status_word(&self) -> u32 {
        let n = self.primary;
        let version = if n.wdt_version > 255 { 255 } else { n.wdt_version };
        let [a, b, c] = n.legacy.before;
        version | (n.legacy_ok as u32) << 8 | (n.ap_deadline.ok as u32) << 9 | (n.ap_config.ok as u32) << 10
            | (self.ap_wdt_ok() as u32) << 11 | (self.used_fallback as u32) << 12 | (n.ap_deadline.err as u32) << 13
            | (n.ap_config.err as u32) << 14 | ((self.found > 1) as u32) << 15 | (a & 15) << 16 | (b & 15) << 20 | (c & 15) << 24
    }
}
const fn parse_wdt_version(prop: Option<&[u8]>) -> Option<u32> {
    match prop {
        None => Some(0),
        Some(&[a, b, c, d]) => Some(u32::from_le_bytes([a, b, c, d])),
        Some(_) => None,
    }
}
const _: () = {
    assert!(matches!(parse_wdt_version(None), Some(0)));
    assert!(matches!(parse_wdt_version(Some(&[2, 0, 0, 0])), Some(2)));
    assert!(parse_wdt_version(Some(&[])).is_none());
    assert!(parse_wdt_version(Some(&[2, 0])).is_none());
    assert!(parse_wdt_version(Some(&[0; 8])).is_none());
    assert!(AP_CFG_CLEAR_MASK == 0xffff_ff00 && CTL_ARM_MASK == 5);
    let sample = ApRegSample { before: 1, after: 0, ok: true, err: false };
    let legacy = Disarm { before: [0; 3], after: [0; 3] };
    let mut node = NodeOutcome { wdt_version: 2, legacy, legacy_ok: true, ap_deadline: sample, ap_config: sample };
    let mut report = DisarmReport { primary: node, found: 1, all_ok: node.ok(), used_fallback: false };
    assert!(report.ap_wdt_ok() && report.status_word() & 0xfff == 0xf02);
    assert!(!DisarmReport { used_fallback: true, ..report }.ap_wdt_ok());
    node.ap_deadline.ok = false;
    report.all_ok = node.ok();
    assert!(!report.ap_wdt_ok());
    node.wdt_version = 1;
    report.all_ok = node.ok();
    assert!(node.ok() && report.ap_wdt_ok());
};

pub fn watchdog_reg(root: adt::Node, io: adt::Node, node: adt::Node, index: usize) -> Option<Region> {
    adt::translate_reg(root, io, node, index, index == 0)
}

pub fn parse_node(root: adt::Node, io: adt::Node, node: adt::Node) -> Option<NodeSpec> {
    let reg0 = watchdog_reg(root, io, node, 0)?;
    let wdt_version = parse_wdt_version(node.prop("wdt-version"))?;
    let ap = |i| if wdt_version >= 2 { watchdog_reg(root, io, node, i) } else { None };
    Some(NodeSpec { reg0, wdt_version, ap_deadline: ap(2), ap_config: ap(3) })
}

pub struct PanicFlag {
    pub pa: u64,
    pub value: u32,
    pub bit: u32,
}

impl PanicFlag {
    pub fn is_set(&self) -> bool { self.value & (1 << self.bit) != 0 }
}

pub fn read_panic_flag(root: adt::Node, io: adt::Node, args: Option<&AppleBootArgs>) -> Option<PanicFlag> {
    if !adt::enabled(io) { return None; }
    let mut sample = None;
    io.children(1, |node| {
        if !adt::enabled(node) || !matches!(node.name(), b"wdt" | b"wdt0")
            || !parse_wdt_version(node.prop("wdt-version")).is_some_and(|v| v >= 2) {
            return true;
        }
        sample = (|| {
            let bit = u32::from_le_bytes(node.prop("panic-save-flag-bit")?.try_into().ok()?);
            let r = adt::translate_reg(root, io, node, 1, false)?;
            if bit >= 32 || r.size < 4 || r.base & 3 != 0 { return None; }
            let value = Registers::map(r, 4, args).ok()?.read(0).ok()?;
            Some(PanicFlag { pa: r.base, value, bit })
        })();
        sample.is_none()
    })?;
    sample
}

fn ap_register(region: Option<Region>, mask: u32, name: &str, args: Option<&AppleBootArgs>) -> ApRegSample {
    let mut sample = ApRegSample::default();
    let result = (|| {
        let r = region.ok_or("missing register window")?;
        let reg = Registers::map(r, 4, args)?;
        sample.before = reg.read(0)?;
        reg.write(0, sample.before & mask)?;
        sample.after = reg.read(0)?;
        sample.ok = sample.after & !mask == 0;
        if mask == 0 {
            say!("WDT AP deadline {:#x} {:#x} ({} ms) -> {:#x}", r.base, sample.before, sample.before, sample.after);
        } else {
            say!("WDT AP config {:#x} {:#x} -> {:#x}", r.base, sample.before, sample.after);
        }
        Ok::<(), &'static str>(())
    })();
    if let Err(e) = result { say!("WDT AP {name}: {e}"); }
    sample.err = !sample.ok;
    sample
}
pub fn disarm_node(spec: NodeSpec, name: &str, args: Option<&AppleBootArgs>, mmu_on: bool, reboot: &mut Option<Registers>) -> NodeOutcome {
    let mut out = NodeOutcome { wdt_version: spec.wdt_version, ..NodeOutcome::default() };
    let pa = spec.reg0.base;
    let access = reach(pa, 0x30, true, args, mmu_on);
    say!("ADT /arm-io/{name} at {pa:#x}");
    say!("AT probe WDT pa={pa:#x}: {}", access.name());
    let result = (|| {
        let reg = if matches!(arch::current_el(), 1 | 2) {
            let r = Registers::map(spec.reg0, 0x30, args)?;
            for (i, off) in CTL_OFFSETS.into_iter().enumerate() {
                out.legacy.before[i] = r.read(off as u32)?;
                r.write(off as u32, 0)?;
            }
            for (i, off) in CTL_OFFSETS.into_iter().enumerate() { out.legacy.after[i] = r.read(off as u32)?; }
            Some(r)
        } else {
            let addr = access.addr().filter(|_| spec.reg0.size >= 0x30 && pa != 0 && pa & 3 == 0).ok_or("invalid WDT mapping")?;
            out.legacy = unsafe { disarm(addr) };
            None
        };
        let [a, b, c] = out.legacy.before;
        let [x, y, z] = out.legacy.after;
        say!("WDT {pa:#x} v{} CTL WD0/1/2 {a:#x}/{b:#x}/{c:#x} -> {x:#x}/{y:#x}/{z:#x}", spec.wdt_version);
        out.legacy_ok = out.legacy.after.iter().all(|v| v & CTL_ARM_MASK == 0);
        if out.legacy_ok && (reboot.is_none() || matches!(name, "wdt" | "wdt0")) { *reboot = reg; }
        Ok::<(), &'static str>(())
    })();
    if let Err(e) = result { say!("WDT {name}: {e}"); }
    if spec.wdt_version >= 2 {
        out.ap_deadline = ap_register(spec.ap_deadline, 0, "deadline", args);
        out.ap_config = ap_register(spec.ap_config, AP_CFG_CLEAR_MASK, "config", args);
    }
    out
}

/// (Channel-relative offset, value). Restart the count after enabling reset as well.
const fn reset_sequence(bite: u32) -> [(u32, u32); 6] {
    [(0x0c, 0), (0x00, 0), (0x04, bite), (0x08, bite), (0x0c, 1 << 2), (0x00, 0)]
}

fn arm_reset_channel(r: dart_hw::Registers, base: u32, bite: u32) -> dart_hw::Result<()> {
    for (off, value) in reset_sequence(bite) {
        r.write(base + off, value)?;
    }
    let start = arch::cntpct();
    let ticks = crate::timer_freq() / 20;
    while arch::cntpct().wrapping_sub(start) < ticks {}
    Ok(())
}

/// Arms legacy WDT channel 1 to force a hardware SoC reset after `secs` seconds (24 MHz clock).
pub fn arm(r: dart_hw::Registers, secs: u64) -> dart_hw::Result<()> {
    let freq = crate::timer_freq();
    let ticks = secs.clamp(1, 120).saturating_mul(freq).min(u64::from(u32::MAX)) as u32;
    for (off, value) in reset_sequence(ticks) {
        r.write(0x10 + off, value)?;
    }
    Ok(())
}

/// Try channel 1 with a counter crossing, then an immediate match, then channels 0 and 2.
pub fn reboot(r: dart_hw::Registers) -> dart_hw::Result<()> {
    let mut result = Ok(());
    for (base, bite) in [(0x10, 1), (0x10, 0), (0x00, 1), (0x20, 1)] {
        if let Err(e) = arm_reset_channel(r, base, bite) {
            result = Err(e);
        }
    }
    result
}

/// # Safety
/// `base` must be the address `arch::translate` accepted for the watchdog's register page.
pub unsafe fn disarm(base: usize) -> Disarm {
    let mut d = Disarm::default();
    for (i, off) in CTL_OFFSETS.into_iter().enumerate() {
        d.before[i] = arch::read32(base + off);
        arch::write32(base + off, 0);
    }
    arch::dsb();
    for (i, off) in CTL_OFFSETS.into_iter().enumerate() {
        d.after[i] = arch::read32(base + off);
    }
    d
}
