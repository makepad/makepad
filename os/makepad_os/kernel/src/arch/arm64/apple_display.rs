//! t8132 HDMI discovery. Only the FDT page-table carveouts and our own DMA are CPU-accessible.
use super::{apple_dma::{AppleDma, AppleDmaBuf}, apple_hw::{self, LogWriter, Regs, TimerClock}};
use apple_dart::{layout::t8110, AttachError, IoProt, LockedStream, Owner, PtWindow, PteFormat, DART_PAGE_SIZE, PTES_PER_TABLE};
use apple_hid_display::dcp::{self, AfkEndpoint, AfkError, AfkEvent, AfkLink, SharedMem};
use apple_rtkit::{mailbox, rtkit, BootState, BufferProvider, MailboxKind, MboxMsg, Rtkit, RtkitError, RtkitEvent};
use alloc::{rc::Rc, string::String, vec, vec::Vec};
use core::cell::{Cell, Ref, RefCell};
use core::fmt::Write;
use makepad_os_core::{apple_dart as dart, arm64::PteFlags, dtb::{DtbNode, DtbView}};
use makepad_os_core::{drv::{Clock, DmaAlloc, DmaMem, Mmio}, hal::HalError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayStage { Off, Discovery }

pub const fn display_stage(chip: u16) -> DisplayStage {
    if chip == 0x8132 { DisplayStage::Discovery } else { DisplayStage::Off }
}

pub struct DisplayBringup { status: &'static str }
impl DisplayBringup {
    pub fn offline() -> Self { Self { status: "offline" } }
    pub fn status(&self) -> &str { self.status }
    pub fn probe_and_discover(dtb: &DtbView, chip: u16, boot_fb_pa: Option<u64>, log: &mut dyn Write) -> Self {
        if display_stage(chip) == DisplayStage::Off { return Self::offline(); }
        let mut probe = Probe { log, partial: false };
        let status = match probe.run(dtb, boot_fb_pa) {
            Err(Fault::SError) => {
                let _ = writeln!(probe.log, "[disp] SERROR pending — halting display probe and disabling kexec");
                return Self { status: "SError pending; kexec disabled" };
            }
            Err(Fault::Unavailable(reason) | Fault::Pinned(reason)) => reason,
            Ok(false) => "no display nodes in FDT",
            Ok(true) if probe.partial => "discovery incomplete",
            Ok(true) => "discovery complete",
        };
        let display = Self { status };
        let _ = writeln!(probe.log, "[disp] {}", display.status());
        display
    }

    pub fn quiesce_for_kexec(&mut self, _log: &mut dyn Write) -> apple_hw::Result<()> {
        // The handoff checks the boot-wide owner bits immediately after this call.
        if apple_hw::serror_pending() { apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_SERROR); }
        Ok(())
    }
}

enum Fault { SError, Unavailable(&'static str), Pinned(&'static str) }
impl From<&'static str> for Fault {
    fn from(reason: &'static str) -> Self { Self::Unavailable(reason) }
}
type Result<T> = core::result::Result<T, Fault>;

// Check even after a synchronous abort. This interlock stays set until a watchdog reboot.
fn checked<T>(value: apple_hw::Result<T>) -> Result<T> {
    if apple_hw::serror_pending() {
        apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_SERROR);
        Err(Fault::SError)
    } else { Ok(value?) }
}

fn cell<const N: usize>(node: &DtbNode, key: &'static str, count: usize, index: usize) -> Result<[u8; N]> {
    let bytes = node.prop(key).filter(|p| p.value.len() == count * N).ok_or(key)?.value;
    Ok(bytes.chunks_exact(N).nth(index).and_then(|b| b.try_into().ok()).ok_or(key)?)
}

struct Window { pa: u64, regs: Regs }
impl Window {
    fn map(range: Option<(u64, u64)>, len: u32) -> Result<Self> {
        let (pa, _) = range.filter(|&(_, size)| size >= u64::from(len)).ok_or("missing or short reg")?;
        Ok(Self { pa, regs: Regs::map(pa, len)? })
    }
}

#[derive(Clone, Copy)]
struct PtRegion { start: u64, end: u64, l2: u64, regs: Regs }
impl PtRegion {
    fn map(node: &DtbNode, index: usize) -> Result<Self> {
        let word = |i| cell(node, "apple,pt-region", 6, 3 * index + i).map(u64::from_be_bytes);
        let (start, end, l2) = (word(0)?, word(1)?, word(2)?);
        let len = end.checked_sub(start).filter(|&n| n <= 1 << 20).ok_or("invalid pt-region size")?;
        if start == 0 || start & 7 != 0 || l2 % DART_PAGE_SIZE != 0 || l2 < start || end.saturating_sub(l2) < DART_PAGE_SIZE {
            return Err("no complete L2 table in pt-region".into());
        }
        let regs = Regs::map_flags(start, len as u32, PteFlags::NormalNcDma)?;
        Ok(Self { start, end, l2, regs })
    }
    fn table(self, pa: u64) -> Option<Regs> {
        (pa % DART_PAGE_SIZE == 0 && pa >= self.start && self.end.saturating_sub(pa) >= DART_PAGE_SIZE)
            .then(|| self.regs.sub((pa - self.start) as u32, DART_PAGE_SIZE as u32))
    }
}

struct Probe<'a> { log: &'a mut dyn Write, partial: bool }
impl Probe<'_> {
    // Ordinary faults skip one block. An SError unwinds the entire probe, including nested walks.
    fn block<T>(&mut self, name: &str, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<Option<T>> {
        checked(Ok(()))?;
        let result = f(self);
        checked(Ok(()))?;
        match result {
            Err(Fault::Unavailable(reason)) => {
                let _ = writeln!(self.log, "[disp] {name}: {reason}");
                self.partial = true;
                Ok(None)
            }
            other => other.map(Some),
        }
    }

    fn read<const N: usize>(&mut self, window: &Window, offsets: [u32; N]) -> Result<[u32; N]> {
        let mut values = [0; N];
        for (off, value) in offsets.into_iter().zip(&mut values) {
            checked(Ok(()))?;
            *value = checked(window.regs.read(off))?;
        }
        Ok(values)
    }

    fn run(&mut self, dtb: &DtbView, fb: Option<u64>) -> Result<bool> {
        checked(Ok(()))?;
        let find = |compat| dtb.find_node(|n| n.is_enabled() && n.is_compatible(compat));
        let hpd = find("makepad,apple-hdmi-hpd");
        if let Some(node) = hpd {
            self.block("hpd", |p| {
                let pin = Window::map(node.reg(0), 4)?;
                let [raw] = p.read(&pin, [0])?;
                let _ = writeln!(p.log, "[disp] hpd reg={:#x} raw={raw:#010x} hpd={}", pin.pa, raw & 1);
                Ok(())
            })?;
        }
        let phy = find("makepad,apple-dptx-phy");
        let cold_phy = if let Some(node) = phy {
            self.block("dptx-phy", |p| p.phy(&node))?.unwrap_or(false)
        } else {
            false
        };
        let mut pipes = [None; 3];
        let mut count = 0;
        dtb.find_node(|n| {
            if n.is_enabled() && n.is_compatible("makepad,apple-dcp") {
                pipes[count] = Some(*n);
                count += 1;
            }
            count == pipes.len()
        });
        let mut live = [None; 2];
        for node in pipes.into_iter().flatten() {
            let pt = self.block("pipe", |p| p.pipe(&node, fb))?.flatten();
            if let Some(slot) = node.prop("apple,ufp").and_then(|p| p.as_u32()).and_then(|u| live.get_mut(u as usize)) {
                *slot = pt.map(|regions| (node, regions));
            }
        }
        if apple_hw::dma_owners_outstanding() & apple_hw::DMA_OWNER_DCP != 0 {
            return Err(Fault::Pinned("DCP DMA already outstanding"));
        }
        for (u, pipe) in live.into_iter().enumerate() {
            if let Some((node, [fw, scan])) = pipe {
                self.block("discovery", |p| p.discover(&node, u, fw, scan, cold_phy))?;
            } else { self.partial = true; }
        }
        checked(Ok(()))?;
        apple_hw::clear_dma_owner(apple_hw::DMA_OWNER_DCP);
        Ok(hpd.is_some() || phy.is_some() || count != 0)
    }

    fn domains(&mut self, node: &DtbNode, label: &str) -> Result<(Vec<Option<u32>>, bool)> {
        let bytes = node.prop("apple,pmgr-ps-reg").map_or(&[][..], |p| p.value);
        let (words, tail) = bytes.as_chunks::<8>();
        if !tail.is_empty() {
            let _ = writeln!(self.log, "[disp] {label} malformed PMGR list");
            self.partial = true;
            return Ok((Vec::new(), false));
        }
        let mut states = Vec::with_capacity(words.len());
        let mut all_on = !words.is_empty();
        for &word in words {
            let pa = u64::from_be_bytes(word);
            let state = self.block("pmgr", |_| checked(apple_hw::pmgr_state(pa)))?;
            all_on &= state.is_some_and(|v| v & 0xf0 == 0xf0);
            states.push(state);
        }
        Ok((states, all_on))
    }

    fn phy(&mut self, node: &DtbNode) -> Result<bool> {
        let (states, all_on) = self.domains(node, "dptx-phy")?;
        let _ = writeln!(self.log, "[disp] dptx-phy pmgr={states:x?} all_on={all_on}");
        if !all_on {
            let bytes = node.prop("apple,pmgr-ps-reg").ok_or("missing PHY power chain")?.value;
            let (words, tail) = bytes.as_chunks::<8>();
            if words.is_empty() || !tail.is_empty() { return Err("invalid PHY power chain".into()); }
            for &word in words { checked(apple_hw::pmgr_power_on(u64::from_be_bytes(word)))?; }
            let (states, on) = self.domains(node, "dptx-phy")?;
            let _ = writeln!(self.log, "[disp] dptx-phy powered pmgr={states:x?} all_on={on}");
            if !on { return Err("PHY power not confirmed".into()); }
        }
        let [wrapper, src] = self.read(&Window::map(node.reg(1), 0x100)?, [0, 0x10])?;
        let _ = writeln!(self.log, "[disp] dptx-phy block0[0]={wrapper:#x} src_sel={src:#x} ufp_bits={:#x}", src & 0xf);
        let [r0, r10] = self.read(&Window::map(node.reg(0), 0x100)?, [0, 0x10])?;
        let _ = writeln!(self.log, "[disp] dptx-phy block1[0]={r0:#x} [0x10]={r10:#x}");
        Ok(!all_on)
    }

    fn pipe(&mut self, node: &DtbNode, fb: Option<u64>) -> Result<Option<[PtRegion; 2]>> {
        let asc_reg = node.reg_by_name("asc");
        let asc = asc_reg.map_or(0, |r| r.0);
        let ufp = node.prop("apple,ufp").and_then(|p| p.as_u32());
        let _ = writeln!(self.log, "[disp] pipe ufp={ufp:?} asc={asc:#x}");
        let darts = [("fw", "dart-dcp", "dart-dcp-blk"), ("scan", "dart-disp", "dart-disp-blk")];
        let mut regions = [None; 2];
        for (i, (name, _, _)) in darts.iter().enumerate() {
            regions[i] = self.block(name, |p| {
                let pt = PtRegion::map(node, i)?;
                p.inspect_l2(name, pt, if i == 1 { fb } else { None })?;
                Ok(pt)
            })?;
        }
        let (states, all_on) = self.domains(node, "pipe")?;
        let cpu_autopm = states.len() >= 2
            && states[..states.len() - 1].iter().all(|s| s.is_some_and(|v| v & 0xf0 == 0xf0))
            && states.last().is_some_and(|s| s.is_some_and(|v| (v & 0x1000_000f) == 0x1000_000f));
        let _ = writeln!(self.log, "[disp] pipe ufp={ufp:?} asc={asc:#x} pmgr={states:x?} all_on={all_on} autopm={cpu_autopm}");
        if !all_on && !cpu_autopm {
            let _ = writeln!(self.log, "[disp] pipe ufp={ufp:?} asc={asc:#x} pmgr gated — skipping MMIO");
            return Ok(None);
        }
        for (i, (_, name, blk)) in darts.into_iter().enumerate() {
            self.block(name, |p| {
                let window = Window::map(node.reg_by_name(name), 0x1800)?;
                let blk_pa = node.reg_by_name(blk).map(|r| r.0);
                let _ = writeln!(p.log, "[disp] {name} pa={:#x} blk={blk_pa:x?}", window.pa);
                p.dart(node, i, window, regions[i])
            })?;
        }
        let asc = self.block("asc", |p| {
            let asc = Window::map(asc_reg, 0x8118)?;
            let [ctrl, stat, a2i, i2a] = p.read(&asc, [0x44, 0x48, 0x8110, 0x8114])?;
            let _ = writeln!(p.log, "[disp] ASC CPU_CONTROL={ctrl:#x} CPU_STATUS={stat:#x} A2I_CONTROL={a2i:#x} I2A_CONTROL={i2a:#x}");
            Ok(())
        })?;
        Ok(match (regions, asc) {
            ([Some(fw), Some(scan)], Some(())) => Some([fw, scan]),
            _ => None,
        })
    }

    fn inspect_l2(&mut self, name: &str, pt: PtRegion, fb: Option<u64>) -> Result<()> {
        let _ = writeln!(self.log, "[disp] {name} pt-region=[{:#x},{:#x}) read l2={:#x}", pt.start, pt.end, pt.l2);
        let l2 = pt.table(pt.l2).ok_or("invalid L2")?;
        let (mut valid, mut visited, mut found) = (0, 0u64, false);
        for slot in 0..PTES_PER_TABLE {
            let entry = checked(l2.read64(slot as u32 * 8))?;
            if entry & 1 == 0 { continue; }
            let pa = PteFormat::V2.paddr(entry);
            if valid < 4 { let _ = writeln!(self.log, "[disp] {name} l2[{slot}]={entry:#018x} paddr={pa:#x}"); }
            valid += 1;
            let Some(table) = pt.table(pa) else { continue };
            // A 1 MiB carveout holds at most 64 tables. Scan each aliased leaf table once.
            let bit = 1u64 << ((pa - pt.start) / DART_PAGE_SIZE);
            if visited & bit != 0 { continue; }
            visited |= bit;
            let (mut leaves, mut shown) = (0usize, 0usize);
            for idx in 0..PTES_PER_TABLE {
                let leaf = checked(table.read64(idx as u32 * 8))?;
                if leaf & 1 == 0 { continue; }
                let lpa = PteFormat::V2.paddr(leaf);
                if shown < 2 && valid <= 2 {
                    let _ = writeln!(self.log, "[disp] {name} l2[{slot}] leaf[{idx}]={leaf:#018x} pa={lpa:#x}");
                    shown += 1;
                }
                leaves += 1;
                if let Some(fb) = fb {
                    if !found && lpa == (fb & !(DART_PAGE_SIZE - 1)) {
                        let word = ((fb % DART_PAGE_SIZE) / 4) as u16;
                        if PteFormat::V2.subpage(leaf).is_some_and(|(lo, hi)| (lo..=hi).contains(&word)) {
                            let _ = writeln!(self.log, "[disp] boot_fb={fb:#x} l2[{slot}] leaf[{idx}]={leaf:#018x}");
                            found = true;
                        }
                    }
                }
            }
            if valid <= 2 { let _ = writeln!(self.log, "[disp] {name} l2[{slot}] leaves_valid={leaves}"); }
        }
        let _ = writeln!(self.log, "[disp] {name} l2 valid={valid}");
        if let Some(fb) = fb { let _ = writeln!(self.log, "[disp] scan boot_fb={fb:#x} mapped_in_region={found}"); }
        Ok(())
    }

    fn dart(&mut self, node: &DtbNode, i: usize, window: Window, pt: Option<PtRegion>) -> Result<()> {
        let [p1, p2, p3, p4, err, lo, hi, cfg, en0] = self.read(&window, [
            dart::PARAMS1, dart::PARAMS2, dart::PARAMS3, dart::PARAMS4, dart::ERROR,
            dart::ERROR_ADDR_LO, dart::ERROR_ADDR_HI, dart::PROTECT, dart::ENABLE_STREAMS,
        ])?;
        let (pa_bits, va_bits) = dart::address_widths(p3);
        let num_sids = p4 & t8110::PARAMS4_NUM_SIDS_MASK;
        let _ = writeln!(self.log, "[disp] params=[{p1:#x},{p2:#x},{p3:#x},{p4:#x}] error={err:#x} addr={hi:#x}:{lo:08x}");
        let _ = writeln!(self.log, "[disp] config={cfg:#x} locked={} va_bits={va_bits} pa_bits={pa_bits} num_sids={num_sids} en0={en0:#x}", cfg & 1 != 0);
        let sid = u32::from_be_bytes(cell(node, "apple,dart-sid", 2, i)?);
        let mask = u32::from_be_bytes(cell(node, "apple,dart-sid-mask", 2, i)?);
        let base = u64::from_be_bytes(cell(node, "apple,dart-vm-base", 2, i)?);
        let size = u64::from_be_bytes(cell(node, "apple,dart-vm-size", 2, i)?);
        let _ = writeln!(self.log, "[disp] primary={sid} sid_mask={mask:#x} vm_base={base:#x} vm_size={size:#x}");
        for s in (0u32..32).filter(|&s| mask & (1 << s) != 0 && s != sid).chain(core::iter::once(sid)) {
            if s >= num_sids || s > u8::MAX.into() {
                let _ = writeln!(self.log, "[disp] sid={s} outside implemented streams");
                continue;
            }
            let [tcr, ttbr] = self.read(&window, [dart::tcr(s as u8), dart::ttbr(s as u8)])?;
            if s != sid && tcr == 0 && ttbr == 0 { continue; }
            if tcr & t8110::TCR_REMAP_ENABLE != 0 && ttbr & t8110::TTBR_VALID == 0 {
                let target = (tcr >> t8110::TCR_REMAP_SID_SHIFT) & t8110::TCR_REMAP_SID_MASK;
                let _ = writeln!(self.log, "[disp] sid={s} remap={target} tcr={tcr:#x} invalid_ttbr={ttbr:#x}");
                continue;
            }
            let root = u64::from((ttbr & dart::TTBR_READBACK_MASK) >> 2) << 14;
            let _ = writeln!(self.log, "[disp] sid={s} tcr={tcr:#x} ttbr={ttbr:#x} root_pa={root:#x}");
            if ttbr & 1 != 0 && tcr & dart::TCR_THREE_LEVEL != 0 {
                if let Some(table) = pt.and_then(|pt| pt.table(root)) {
                    let slot = (base >> 36) & 0x7ff;
                    let _ = writeln!(self.log, "[disp] read root={root:#x} l1[{slot}]");
                    let entry = checked(table.read64(slot as u32 * 8))?;
                    let _ = writeln!(self.log, "[disp] l1[{slot}]={entry:#018x} paddr={:#x}", PteFormat::V2.paddr(entry));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct PtRegionWindow(PtRegion);
impl PtRegionWindow {
    fn offset(&self, pa: u64) -> Option<u32> {
        (pa.checked_add(8)? <= self.0.end && !apple_hw::serror_pending())
            .then_some(())?;
        pa.checked_sub(self.0.start)?.try_into().ok()
    }
}
impl PtWindow for PtRegionWindow {
    fn contains(&self, pa: u64) -> bool { self.0.table(pa).is_some() }
    fn r64(&self, pa: u64) -> Option<u64> { checked(self.0.regs.read64(self.offset(pa)?)).ok() }
    fn w64(&mut self, pa: u64, v: u64) -> Option<()> { checked(self.0.regs.write64(self.offset(pa)?, v)).ok() }
}

// A synchronous abort on a posted TLB command must also fail the following idle check.
// All later accesses on this bus fail closed, including the mailbox's 64-bit FIFO accesses.
struct DisplayRegs { regs: Regs, faults: u32, inbox_only: Cell<bool> }
impl DisplayRegs {
    fn new(regs: Regs) -> Self {
        Self { regs, faults: apple_hw::seam_faults(), inbox_only: Cell::new(false) }
    }
    fn ok(&self) -> bool { apple_hw::seam_faults() == self.faults && !apple_hw::serror_pending() }
}
impl Mmio for DisplayRegs {
    fn r8(&self, off: u32) -> u8 { if self.ok() { self.regs.r8(off) } else { u8::MAX } }
    fn r16(&self, off: u32) -> u16 { if self.ok() { self.regs.r16(off) } else { u16::MAX } }
    fn r32(&self, off: u32) -> u32 {
        if self.inbox_only.get() && off == MailboxKind::AscV6.regs().i2a_control { return mailbox::CONTROL_EMPTY; }
        if self.ok() { self.regs.r32(off) } else { u32::MAX }
    }
    fn r64(&self, off: u32) -> u64 { if self.ok() { self.regs.r64(off) } else { u64::MAX } }
    fn w8(&self, off: u32, v: u8) { if self.ok() { self.regs.w8(off, v); } }
    fn w16(&self, off: u32, v: u16) { if self.ok() { self.regs.w16(off, v); } }
    fn w32(&self, off: u32, v: u32) { if self.ok() { self.regs.w32(off, v); } }
    fn w64(&self, off: u32, v: u64) { if self.ok() { self.regs.w64(off, v); } }
}

type Stream = LockedStream<DisplayRegs, PtRegionWindow, AppleDma, TimerClock>;
fn attach_dart(node: &DtbNode, side: usize, pt: PtRegion, log: &mut dyn Write) -> Result<Stream> {
    let (name, blk) = [("dart-dcp", "dart-dcp-blk"), ("dart-disp", "dart-disp-blk")][side];
    let regs = Window::map(node.reg_by_name(name), 0x1800)?.regs;
    let count = checked(regs.read(t8110::PARAMS4))? & t8110::PARAMS4_NUM_SIDS_MASK;
    let primary = u16::try_from(u32::from_be_bytes(cell(node, "apple,dart-sid", 2, side)?)).map_err(|_| "invalid SID")?;
    let mask = u32::from_be_bytes(cell(node, "apple,dart-sid-mask", 2, side)?);
    let mut sids = vec![primary];
    sids.extend((0..count.min(32) as u16).filter(|&sid| sid != primary && mask & (1 << sid) != 0));
    let mut instances = vec![DisplayRegs::new(regs)];
    if let Some(range) = node.reg_by_name(blk) { instances.push(DisplayRegs::new(Window::map(Some(range), 0x1800)?.regs)); }
    let base = u64::from_be_bytes(cell(node, "apple,dart-vm-base", 2, side)?);
    let size = u64::from_be_bytes(cell(node, "apple,dart-vm-size", 2, side)?);
    let ram = 0x100_0000_0000;
    match Stream::attach(instances, PtRegionWindow(pt), AppleDma, TimerClock, &sids, base, size, (ram, pt.start.saturating_sub(ram))) {
        Ok(s) => {
            let _ = writeln!(log, "[disp] {name} attach ok: levels={} fw_slots={} sids={:?}", s.levels(), s.firmware_slot_count(), s.sids());
            Ok(s)
        }
        Err(e) => {
            let _ = writeln!(log, "[disp] {name} attach err: {e:?}");
            if matches!(e, AttachError::LeakedSlot { .. }) {
                apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
                return Err(Fault::Pinned("DART contains outstanding OS DMA"));
            }
            Err("DART attach failed".into())
        }
    }
}

fn restore(dart: Stream, buffers: Vec<AppleDmaBuf>, log: &mut dyn Write) -> Result<()> {
    if let Err(e) = checked(Ok(())) {
        core::mem::forget((dart, buffers));
        return Err(e);
    }
    match dart.release() {
        Ok(mut dma) => {
            if let Err(e) = checked(Ok(())) {
                core::mem::forget(buffers);
                return Err(e);
            }
            for b in buffers { dma.free(b); }
            checked(Ok(()))
        }
        Err((dart, err)) => {
            let _ = writeln!(log, "[disp] DART release failed: {err:?}; DMA retained");
            core::mem::forget((dart, buffers));
            Err(Fault::Pinned("DART snapshot restoration failed; kexec disabled"))
        }
    }
}

fn scan_test(mut dart: Stream, u: usize, log: &mut dyn Write) -> Result<()> {
    apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
    let mut buffers = Vec::new();
    let test = (|| {
        let b = AppleDma.alloc(DART_PAGE_SIZE as usize, false).map_err(|_| "scan allocation failed")?;
        let pa = b.bus();
        buffers.push(b);
        let iova = dart.alloc_iova(DART_PAGE_SIZE).ok_or("no scan IOVA")?;
        dart.map(iova, pa, DART_PAGE_SIZE, IoProt::RW).map_err(|_| "scan map failed")?;
        if dart.translate(iova) != Some((pa, IoProt::RW, Owner::Stage2)) { return Err("scan translation mismatch"); }
        dart.unmap(iova, DART_PAGE_SIZE).map_err(|_| "scan unmap failed")?;
        if dart.translate(iova).is_some() { return Err("scan mapping still present"); }
        Ok((iova, pa))
    })();
    let fault = dart.error_status();
    if let Some(f) = fault { let _ = writeln!(log, "[disp] scan_dart fault={f:x?}"); }
    restore(dart, buffers, log)?;
    let (iova, pa) = test?;
    if fault.is_some() { return Err("scan DART fault".into()); }
    let _ = writeln!(log, "[disp] ufp={u} scan_dart self-test PASS (iova={iova:#x} pa={pa:#x})");
    Ok(())
}

struct FwDmaState {
    dart: Stream,
    buffers: Vec<AppleDmaBuf>,
    ranges: Vec<(u64, u64)>,
    alloc_count: usize,
}

#[derive(Clone)]
struct DartBuffers(Rc<RefCell<FwDmaState>>);
impl BufferProvider for DartBuffers {
    fn alloc_buffer(&mut self, ep: u8, bytes: usize) -> core::result::Result<u64, HalError> {
        if bytes == 0 || apple_hw::serror_pending() { return Err(HalError::InvalidArg); }
        let len = bytes.checked_next_multiple_of(DART_PAGE_SIZE as usize).ok_or(HalError::InvalidArg)?;
        let mut state = self.0.borrow_mut();
        let iova = state.dart.alloc_iova(len as u64).ok_or(HalError::NoSpace)?;
        let b = AppleDma.alloc(len, false)?;
        let pa = b.bus();
        apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
        // map can fail after publishing a descriptor. Retain the target even on that path.
        state.buffers.push(b);
        let mapped = state.dart.map(iova, pa, len as u64, IoProt::RW);
        state.ranges.push((iova, if mapped.is_ok() { len as u64 } else { 0 }));
        mapped?;
        state.alloc_count += 1;
        let _ = writeln!(LogWriter, "[disp] fw_dart alloc ep={ep:#x} bytes={bytes} iova={iova:#x} pa={pa:#x}");
        if ep == rtkit::EP_OSLOG && iova >= 1 << 36 { let _ = writeln!(LogWriter, "[disp] OSLOG IOVA {iova:#x} exceeds 36 bits"); }
        Ok(iova)
    }
}

type Kit = Rtkit<DisplayRegs, DartBuffers, TimerClock>;
struct EndpointLink<'a> {
    kit: &'a mut Kit, ep: u8, index: Option<usize>, error: Option<RtkitError>, first: Vec<u64>,
    syslog: Option<u8>,
}
impl EndpointLink<'_> {
    fn shared_buf(&self) -> Option<Ref<'_, AppleDmaBuf>> {
        let i = self.index?;
        self.kit.mailbox().mmio().ok().then(|| Ref::map(self.kit.buffers().0.borrow(), |state| &state.buffers[i]))
    }
}
impl SharedMem for EndpointLink<'_> {
    fn read(&self, off: usize, dst: &mut [u8]) {
        if let Some(b) = self.shared_buf() { b.read(off, dst); }
    }
    fn write(&mut self, off: usize, src: &[u8]) {
        if let Some(b) = self.shared_buf() { b.write(off, src); }
    }
    fn r32(&self, off: usize) -> u32 { self.shared_buf().map_or(u32::MAX, |b| b.r32(off)) }
    fn w32(&mut self, off: usize, v: u32) { if let Some(b) = self.shared_buf() { b.w32(off, v); } }
}
impl AfkLink for EndpointLink<'_> {
    fn send(&mut self, m: u64) -> core::result::Result<(), HalError> {
        self.kit.send(self.ep, m).map_err(|e| { self.error = Some(e); HalError::Io })
    }
    fn recv(&mut self) -> Option<u64> {
        let event = self.kit.poll();
        match event {
            Ok(Some(RtkitEvent::Syslog { index })) => self.syslog = Some(index),
            Ok(Some(RtkitEvent::Crashed { log_iova })) => {
                let _ = writeln!(LogWriter, "[disp] RTKit crashed log_iova={log_iova:#x}");
                self.error = Some(RtkitError::Crashed);
                return None;
            }
            Err(e) => { self.error = Some(e); return None; }
            _ => {}
        }
        // recv also polls when the inbox is empty. Leave hardware consumption to poll above
        // so system events stay visible, and still retrieve messages queued during boot.
        self.kit.mailbox().mmio().inbox_only.set(true);
        let received = self.kit.recv(self.ep);
        self.kit.mailbox().mmio().inbox_only.set(false);
        let m = received.map_err(|e| self.error = Some(e)).ok()??;
        if self.first.len() < 8 { self.first.push(m); }
        Some(m)
    }
    fn alloc_shared(&mut self, bytes: usize) -> core::result::Result<u64, HalError> {
        let mut buffers = self.kit.buffers().clone();
        let iova = buffers.alloc_buffer(self.ep, bytes)?;
        self.index = Some(buffers.0.borrow().buffers.len() - 1);
        Ok(iova)
    }
    fn release_shared(&mut self) { self.index = None; }
}

fn ascii(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| if (0x20..=0x7e).contains(&b) { char::from(b) } else { '.' }).collect()
}

fn drain_entries(afk: &mut AfkEndpoint<EndpointLink>, u: usize, ep: u8, shown: &mut usize, log: &mut dyn Write) -> bool {
    let mut init_done = false;
    while let Some((ch, m)) = afk.take() {
        if *shown >= 16 { continue; }
        *shown += 1;
        let head = &m.payload[..m.payload.len().min(32)];
        let _ = writeln!(log, "[disp] ufp={u} ep={ep:#x} EPIC ch={ch} ty={:#x} cat={:#x} tag={} ver={}/{} len={} {head:02x?} {}",
            m.ty, m.category, m.tag, dcp::EPIC_VERSION, dcp::EPIC_SUB_VERSION, m.payload.len(), ascii(head));
    }
    while let Some(qe) = afk.take_raw() {
        if dcp::decode_v2_internal(&qe.payload) == Some(dcp::AFK_V2_OP_INIT_DONE) {
            init_done = true;
            continue;
        }
        if *shown >= 16 { continue; }
        *shown += 1;
        let v2_ch = (qe.payload.len() >= 8).then(|| u16::from_le_bytes([qe.payload[2], qe.payload[3]]));
        let head = &qe.payload[..qe.payload.len().min(48)];
        let _ = writeln!(log, "[disp] ufp={u} ep={ep:#x} QE ch={} v2ch={v2_ch:?} ty={:#x} len={} {head:02x?} {}",
            qe.channel, qe.ty, qe.payload.len(), ascii(head));
    }
    init_done
}

fn endpoint_iomfb(u: usize, ep: u8, events: &mut DetailLog) -> core::result::Result<bool, RtkitError> {
    // ep=0x37 is AppleDCPLinkService (IOMFB RPC, non-AFK). Initializing it without the full
    // AppleDCPLinkService teardown leaves persistent DCP state across warm RTKit quiesce;
    // M2.3 records it passively so zero-reboot kexec remains clean and leaves RPC bring-up to M2.4.
    let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} IOMFB RPC endpoint present (non-AFK; deferred to M2.4)");
    Ok(true)
}

fn corrupt_ring(afk: &AfkEndpoint<EndpointLink>, log: &mut dyn Write) {
    if let (_, Some(rx)) = afk.rings() {
        let mem = afk.link();
        let words = rx.header_words(mem);
        let stride = rx.stride_and_cap(mem).map_or(dcp::BLOCK, |(s, _)| s);
        let mut data = [0; 32];
        mem.read(rx.base + 3 * stride, &mut data);
        let _ = writeln!(log, "[disp] corrupt RX base={:#x} stride={stride:#x} (bufsz,flags,rptr,wptr)={words:x?} data={data:02x?}", rx.base);
    }
}

// Independent per-pipe budgets reserve space for service names even during heavy QE traffic.
struct DetailLog { left: usize }
impl Write for DetailLog {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        if self.left != 0 {
            if s.len() < self.left { LogWriter.write_str(s)?; self.left -= s.len(); }
            else { self.left = 0; LogWriter.write_str("\n[disp] endpoint log budget reached\n")?; }
        }
        Ok(())
    }
}

fn endpoint(kit: &mut Kit, u: usize, ep: u8, events: &mut DetailLog, packets: &mut DetailLog) -> core::result::Result<bool, RtkitError> {
    if ep == dcp::EP_DCPEXPERT { return endpoint_iomfb(u, ep, events); }
    kit.start_endpoint(ep)?;
    let link = EndpointLink { kit, ep, index: None, error: None, first: Vec::new(), syslog: None };
    let mut afk = AfkEndpoint::new(link);
    let mut ready = false;
    let mut stopped = false;
    let mut shown = 0;
    let mut unknown = 0;
    let mut clean = true;
    let mut kit_error = None;
    for shutdown in [false, true] {
        if shutdown && afk.shared().is_none() { break; }
        let sent = if shutdown { afk.shutdown() } else { afk.start() };
        if let Err(e) = sent {
            let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} AFK send shutdown={shutdown} err={e:?}");
            clean = false;
            break;
        }
        let start = TimerClock.now_ns();
        let mut last = start;
        let mut init_done = false;
        let limit = if shutdown { 60_000_000 } else { 150_000_000 };
        while TimerClock.now_ns().wrapping_sub(start) < limit {
            if !afk.link().kit.mailbox().mmio().ok() { kit_error = Some(RtkitError::Buffer(HalError::Io)); break; }
            let event = match afk.poll() {
                Ok(None) if !shutdown && ready => afk.drain_rx(),
                other => other,
            };
            if let Some(index) = afk.link_mut().syslog.take() {
                let _ = writeln!(packets, "[disp] ufp={u} RTKit syslog index={index}");
            }
            if let Some(e) = afk.link_mut().error.take() { kit_error = Some(e); break; }
            match event {
                Ok(None) => {
                    if !shutdown && (init_done || (ready && TimerClock.now_ns().wrapping_sub(last) >= 50_000_000)) { break; }
                    TimerClock.wait(50_000);
                    continue;
                }
                Ok(Some(AfkEvent::Ready)) => {
                    ready = true;
                    let (tx, rx) = afk.rings();
                    let hdr = |r: Option<dcp::Ring>| r.map(|r| r.header_words(afk.link()));
                    let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} AFK READY tx={:x?} rx={:x?}", hdr(tx), hdr(rx));
                    if let Err(e) = afk.send_v2_internal(dcp::AFK_V2_OP_AP_READY) {
                        let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} send_v2_internal(4) err={e:?}");
                    }
                }
                Ok(Some(AfkEvent::Service { channel, name })) => {
                    let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} SERVICE ch={channel} name=\"{}\"", ascii(&name[..name.len().min(events.left)]));
                }
                Ok(Some(AfkEvent::Unknown(m))) => {
                    if unknown < 8 { let _ = writeln!(packets, "[disp] ufp={u} ep={ep:#x} unknown={m:#018x}"); }
                    unknown += 1;
                }
                Ok(Some(AfkEvent::Stopped)) => { stopped = true; break; }
                Ok(Some(_)) => {}
                Err(e) => {
                    let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} AFK err={e:?}");
                    if e == AfkError::Corrupt { corrupt_ring(&afk, packets); }
                    clean = false;
                    if !shutdown { drain_entries(&mut afk, u, ep, &mut shown, packets); break; }
                }
            }
            init_done |= drain_entries(&mut afk, u, ep, &mut shown, packets);
            last = TimerClock.now_ns();
        }
        if shutdown {
            let status = if stopped { "Stopped" } else { "timeout" };
            let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} AFK shutdown {status}");
            clean &= stopped;
        }
    }
    if !ready || unknown != 0 {
        let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} ready={ready} unknown={unknown} first={:016x?}", afk.link().first);
    }
    if let Some(e) = kit_error.or(afk.link().error) { return Err(e); }
    drop(afk);
    let _ = kit.stop_endpoint(ep);
    Ok(clean && ready)
}

fn boot(kit: &mut Kit, running: bool) -> core::result::Result<(), RtkitError> {
    let mb = kit.mailbox();
    mb.enable_outbox();
    let mut hello = None;
    for _ in 0..64 {
        let Some(m) = mb.recv() else { break };
        if m.ep == rtkit::EP_MGMT && rtkit::mgmt_type(m.data) == rtkit::MGMT_HELLO { hello = Some(m.data); break; }
    }
    if running {
        if hello.is_none() && !mb.try_send(MboxMsg::new(rtkit::EP_MGMT, rtkit::pwr_state(rtkit::MGMT_IOP_PWR_STATE, rtkit::PWR_INIT))) {
            return Err(RtkitError::MailboxFull);
        }
        kit.set_iop_wake_sent();
        if let Some(m) = hello { return kit.boot_with_hello(m); }
    }
    kit.boot()
}

fn crashlog(kit: &Kit, pt: PtRegionWindow, log: &mut dyn Write) {
    let Some((iova, size)) = kit.crashlog_buf() else { return };
    let state = kit.buffers().0.borrow();
    let mut buf = [0; 256];
    let len = size.min(buf.len());
    let mut copied = 0;
    while copied < len && !apple_hw::serror_pending() {
        let Some(at) = iova.checked_add(copied as u64) else { break };
        if let Some((i, &(base, span))) = state.ranges.iter().enumerate().find(|(_, &(b, n))| at >= b && at - b < n) {
            let n = (len - copied).min((span - (at - base)) as usize);
            state.buffers[i].read((at - base) as usize, &mut buf[copied..copied + n]);
            copied += n;
        } else {
            let pa = state.dart.translate(at).map_or(at, |(pa, _, _)| pa);
            let Some(word) = pt.r64(pa & !7) else { break };
            buf[copied] = word.to_le_bytes()[(pa & 7) as usize];
            copied += 1;
        }
    }
    let _ = writeln!(log, "[disp] crashlog iova={iova:#x} bytes={size} readable={copied} header={:02x?} ASCII={}",
        &buf[..copied.min(32)], ascii(&buf[..copied]));
}

impl Probe<'_> {
    fn discover(&mut self, node: &DtbNode, u: usize, fw: PtRegion, scan: PtRegion, enum_afk: bool) -> Result<()> {
        if !node.is_compatible("iop,ascwrap-v6") { return Err("unsupported ASC".into()); }
        let scan = attach_dart(node, 1, scan, self.log)?;
        scan_test(scan, u, self.log)?;
        let asc = Window::map(node.reg_by_name("asc"), 0xc000)?.regs;
        let running = checked(asc.read(mailbox::ASC_CPU_CONTROL))? & mailbox::ASC_CPU_CONTROL_RUN != 0;
        let dart = attach_dart(node, 0, fw, self.log)?;
        let state = Rc::new(RefCell::new(FwDmaState { dart, buffers: Vec::new(), ranges: Vec::new(), alloc_count: 0 }));
        let control = (!running).then(|| DisplayRegs::new(asc.sub(0, 0x4000)));
        let mb = DisplayRegs::new(asc.sub(0x8000, 0x4000));
        let mut kit = Kit::new(mb, MailboxKind::AscV6, control, DartBuffers(state.clone()), TimerClock);
        apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
        let probe = boot(&mut kit, running).and_then(|()| {
            let eps: Vec<_> = (0..=u8::MAX).filter(|&ep| kit.has_endpoint(ep)).collect();
            let _ = writeln!(self.log, "[disp] ufp={u} RTKit v{} up, endpoints: {eps:02x?}", kit.version());
            if !enum_afk {
                // M4 DCP firmware retains AFK channel allocations across warm quiesce and hangs
                // AP_PWR_STATE(QUIESCED) once cumulative allocations reach 64; warm Stage-2 kexecs
                // verify RTKit + DART quiesce without leaking additional AFK channels.
                let _ = writeln!(self.log, "[disp] ufp={u} warm re-entry (dptx-phy already on); skipping AFK re-enum");
                return Ok(());
            }
            let mut packets = DetailLog { left: 12 * 1024 };
            let mut events = DetailLog { left: 8 * 1024 };
            for ep in eps.into_iter().filter(|&ep| ep >= rtkit::EP_APP_START) {
                self.partial |= !endpoint(&mut kit, u, ep, &mut events, &mut packets)?;
            }
            Ok(())
        });
        if let Err(err) = probe {
            self.partial = true;
            let mb = kit.mailbox();
            let r = mb.regs();
            let _ = writeln!(self.log, "[disp] ufp={u} RTKit {err:?} state={:?} A2I={:#x} I2A={:#x} fw_dart={:x?}",
                kit.state(), mb.mmio().r32(r.a2i_control), mb.mmio().r32(r.i2a_control), state.borrow().dart.error_status());
            for &(tx, ep, data) in kit.trace() {
                let _ = writeln!(self.log, "[disp] {} ep={ep:#x} {data:#018x}", if tx { "TX" } else { "RX" });
            }
            if kit.state() == BootState::Crashed { crashlog(&kit, PtRegionWindow(fw), self.log); }
            if let Ok((pmgr, _)) = self.domains(node, "RTKit failure") { let _ = writeln!(self.log, "[disp] pmgr={pmgr:x?}"); }
        }
        let quiet = kit.quiesce();
        let _ = writeln!(self.log, "[disp] ufp={u} RTKit quiesce={quiet:?} allocations={}", state.borrow().alloc_count);
        if quiet.is_err() {
            let mb = kit.mailbox();
            let r = mb.regs();
            let _ = writeln!(self.log, "[disp] ufp={u} quiesce fail ap_pwr={:#x} iop_pwr={:#x} A2I={:#x} I2A={:#x} CPU_CTRL={:#x} CPU_STAT={:#x}",
                kit.ap_power(), kit.iop_power(), mb.mmio().r32(r.a2i_control), mb.mmio().r32(r.i2a_control),
                asc.read(mailbox::ASC_CPU_CONTROL).unwrap_or(0), asc.read(0x48).unwrap_or(0));
            for &(tx, ep, data) in kit.trace() {
                let _ = writeln!(self.log, "[disp] q{} ep={ep:#x} {data:#018x}", if tx { "TX" } else { "RX" });
            }
            crashlog(&kit, PtRegionWindow(fw), self.log);
        }
        if let Some(f) = state.borrow().dart.error_status() {
            self.partial = true;
            let _ = writeln!(self.log, "[disp] ufp={u} fw_dart fault={f:x?}");
        }
        if quiet.is_err() || !kit.mailbox().mmio().ok() {
            core::mem::forget(state);
            return Err(Fault::Pinned("DCP quiesce unconfirmed; kexec disabled"));
        }
        drop(kit);
        let state = Rc::try_unwrap(state).map_err(|live| {
            core::mem::forget(live);
            Fault::Pinned("DCP DMA still referenced")
        })?.into_inner();
        restore(state.dart, state.buffers, self.log)?;
        let _ = writeln!(self.log, "[disp] ufp={u} quiesced & DART snapshot restored");
        Ok(())
    }
}
