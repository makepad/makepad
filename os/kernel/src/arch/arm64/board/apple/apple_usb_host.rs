//! USB host controllers for the Apple bring-up: xHCI behind a DART, pumped from the boot loop.
//!
//! * [`XhciHost`] drives one `makepad_os_core::xhci` controller with the USB class drivers
//!   (`makepad_os_usb_class`) on top. The boot loop calls [`XhciHost::poll`] every tick. In the
//!   resident system `apple-svc` calls it when the controller interrupts, or at the deadline
//!   [`DeviceIrq`] names. Input events (keyboards, mice) are queued for the live WM.
//! * [`AppleUsbHost`] is a USB-C port other than the DFU console's (`makepad,apple-usb-host`
//!   in the FDT): its DWC3 is switched to host mode and its xHCI is started through its own
//!   DART stream(s) (`dart` plus optional `dart-blk`, `apple,dart-sid-mask`, and
//!   `apple,dart-vm-base` on M4/T8132). The DFU port (`makepad,apple-usb-drd`, `MAKEPAD1`) is
//!   never touched here.
//!
//! Cost per pass per controller: one drain of the event ring plus the class drivers' polled
//! endpoints (a few register reads when idle). A controller with a proven interrupt takes one
//! pass a second while nothing happens and no class driver polls an endpoint.
use super::apple_dma::AppleDma;
use super::apple_hw::{self, pmgr_power_on, Regs, TimerClock};
use super::apple_aic::media::{self, Engine};
use super::apple_jit::{self, house_policy::{IrqTrust, Verdict, DOUBT_LIMIT}};
use super::apple_pcie_hw::dart_gen;
use super::super::{apple_mmu, sched_arm64, usb_platform::Arm64UsbPlatform, mmu::phys_to_virt, timer};
use alloc::{boxed::Box, collections::VecDeque, format, string::String, vec::Vec};
use core::fmt::Write;
use apple_dart::{Dart, DartFault, IoProt};
use apple_pcie::{ApplePciDmaAlloc, DartDomain, IovaPool};
use makepad_os_core::abi::VirtioInputEvent;
use makepad_os_apple_core::apple_adt::AdtView;
use makepad_os_apple_core::apple_dwc3 as dwc3;
use makepad_os_core::arm64::PteFlags;
use makepad_os_core::drv::{DmaAlloc, Mmio};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::hal::HalError;
use makepad_os_core::xhci::{Controller, Summary};
use makepad_os_usb_class::{ControllerCaps, KernelUsbHost};

/// What one pump may hand on as input at once.
const INPUT_ROOM: usize = 256;
const PAGE_16K: u64 = 16 * 1024;
/// USB-C ports number their controllers from here.
const FIRST_HOST_ID: u8 = 2;

/// The interrupt of one device `apple-svc` owns, and when that device needs its next pass.
/// Routed at the first pass under the scheduler. Until it proves itself, and after it
/// contradicted the device, the device is polled.
pub(super) struct DeviceIrq {
    name: &'static str,
    engine: Option<Engine>,
    lines: Vec<u32>,
    trust: IrqTrust,
    routed: bool,
    armed: bool,
    seen: u32,
}

impl DeviceIrq {
    /// Without an engine or without lines the device is polled for good.
    pub fn new(name: &'static str, engine: Option<Engine>, lines: Vec<u32>) -> Self {
        let engine = engine.filter(|_| !lines.is_empty());
        Self { name, engine, lines, trust: IrqTrust::new(engine.is_some(), timer::monotonic_ns()), routed: false, armed: false, seen: 0 }
    }

    /// Call after reading the device's own pending bit, before draining it. True when the
    /// interrupt fired since the last pass.
    pub fn begin(&mut self) -> bool {
        let Some(engine) = self.engine else { return false };
        if !self.routed {
            // External interrupts stay off until the scheduler runs and another engine has them on.
            if sched_arm64::thread_current() == 0 || !media::ready() { return false; }
            if !media::register_engine(engine, &self.lines, Some(apple_jit::svc_sleep_word())) {
                self.poll_only("cannot be routed");
                return false;
            }
            self.routed = true;
        }
        let hits = media::hits(engine);
        core::mem::replace(&mut self.seen, hits) != hits
    }

    /// Call after draining the device. `work`: its pending bit was up, or it brought data.
    /// `progress`: anything else moved. `attached`: input may come at any moment. `coasts`: so
    /// may a pointer's motion after it.
    pub fn finish(&mut self, woken: bool, work: bool, progress: bool, attached: bool, coasts: bool) {
        // The interrupt of work found in this pass may have arrived during it.
        let woken = woken || work && self.begin();
        let now = timer::monotonic_ns();
        if progress { self.trust.note_work(now); }
        match self.trust.judge(woken, work, now) {
            Verdict::Same => {}
            Verdict::Live => { let _ = writeln!(apple_hw::LogWriter, "[irq] {} live on {:#x?}", self.name, self.lines); }
            Verdict::Off => {
                if let Some(engine) = self.engine { media::disarm(engine); }
                self.poll_only(if work { "missed work" } else { "keeps firing for nothing" });
            }
        }
        if let Some(engine) = self.engine.filter(|_| self.routed && (woken || !self.armed)) {
            self.armed = media::arm_after(engine, work || !woken);
            self.trust.set_armed(self.armed);
            if !self.armed { self.poll_only("is masked as a fault"); }
        }
        apple_jit::note_deadline(now.saturating_add(self.trust.interval(attached, now)));
        if let Some(at) = self.trust.coasting(now).filter(|_| coasts) { apple_jit::note_deadline(at); }
    }

    fn poll_only(&mut self, why: &str) {
        let _ = writeln!(apple_hw::LogWriter, "[irq] {} {:#x?} {why} (doubt limit {DOUBT_LIMIT}); polling", self.name, self.lines);
        self.engine = None;
        self.armed = false;
        self.trust.set_armed(false);
    }

    /// Masks the line before its device goes away.
    pub fn stop(&mut self) {
        if let Some(engine) = self.engine.take().filter(|_| self.routed) { media::disarm(engine); }
    }
}

// Interrupter 0 of the xHCI runtime registers.
const XHCI_RTSOFF: u32 = 0x18;
const XHCI_IMAN0: u32 = 0x20;
const XHCI_IMAN_PENDING: u32 = 1 << 0;

pub struct XhciHost<M: Mmio, A: DmaAlloc> {
    ctl: Box<Controller<M, A>>,
    mmio: M,
    iman: u32,
    irq: DeviceIrq,
    pub dma: A,
    host: KernelUsbHost<Arm64UsbPlatform>,
    pub input_events: u64,
    input_queue: VecDeque<VirtioInputEvent>,
    service_events: Vec<VirtioInputEvent>,
    input_dropped: u64,
}

impl<M: Mmio + Clone, A: DmaAlloc> XhciHost<M, A> {
    pub(super) fn start(mmio: M, mut dma: A, id: u8, irq: DeviceIrq) -> Result<Self, HalError> {
        let ctl = Box::new(Controller::start(mmio.clone(), &mut dma, &TimerClock)?);
        let iman = (mmio.r32(XHCI_RTSOFF) & !0x1f) + XHCI_IMAN0;
        Ok(Self {
            ctl,
            mmio,
            iman,
            irq,
            dma,
            // Share `Arm64UsbPlatform` with `pal_arm64` so job completions, audio ring pumps,
            // and contended registry locks wake PAL waiters, and share `apple_svc_entry`'s sleep
            // word so queued PAL USB jobs wake the core-0 service loop immediately.
            host: KernelUsbHost::new(id, apple_jit::svc_sleep_word()),
            input_events: 0,
            input_queue: VecDeque::with_capacity(INPUT_ROOM),
            service_events: Vec::with_capacity(INPUT_ROOM),
            input_dropped: 0,
        })
    }

    /// Drains the event ring and services the class devices. False once the controller
    /// stopped by itself; the caller then calls [`XhciHost::stop`].
    pub fn poll(&mut self) -> bool {
        if !self.ctl.is_running() {
            return false;
        }
        let pending = self.mmio.r32(self.iman) & XHCI_IMAN_PENDING != 0;
        let woken = self.irq.begin();
        let mut progress = false;
        let mut events = 0u64;
        let mut dropped = 0u64;
        let queue = &mut self.input_queue;
        let mut enqueue = |ev: VirtioInputEvent| {
            events += 1;
            if queue.len() >= INPUT_ROOM {
                let _ = queue.pop_front();
                dropped += 1;
            }
            queue.push_back(ev);
        };
        let mut taken = false;
        let mut more = true;
        for _ in 0..16 {
            self.ctl.set_input_room(INPUT_ROOM);
            let moved = self.ctl.pump_with(&mut self.dma, &TimerClock, &mut enqueue, &mut self.host);
            taken |= self.ctl.took_events();
            more = moved;
            if !moved {
                break;
            }
            progress = true;
        }
        self.service_events.clear();
        let service_events = &mut self.service_events;
        let mut caps = ControllerCaps { ctl: &mut self.ctl, dma: &mut self.dma, clock: &TimerClock, input: &mut enqueue };
        let polled = self.host.service(&mut caps, &mut |ev| service_events.push(ev), INPUT_ROOM);
        for ev in service_events.drain(..) {
            enqueue(ev);
        }
        self.input_events += events;
        self.input_dropped += dropped;
        self.irq.finish(woken, pending || taken, progress || events != 0, self.ctl.summary().devices > 0, false);
        // A class driver's polled endpoints and streams, or steps this pass left: no interrupt tells.
        if polled || more {
            let wait = if more { 0 } else { self.host.poll_ns() };
            apple_jit::note_deadline(timer::monotonic_ns().saturating_add(wait));
        }
        self.ctl.is_running()
    }

    /// Drains all buffered HID input events (in FIFO order) into `out`.
    pub fn drain_input_events(&mut self, out: &mut Vec<VirtioInputEvent>) {
        out.extend(self.input_queue.drain(..));
    }

    pub fn summary(&self) -> Summary {
        self.ctl.summary()
    }

    /// Halts the controller (its DMA stops) and frees its buffers when the halt is confirmed.
    /// Returns the DMA allocator and whether the halt was confirmed.
    pub fn stop(mut self) -> (A, bool) {
        self.irq.stop();
        let quiet = self.ctl.is_quiet() || self.ctl.halt_with(&TimerClock, &mut self.host);
        self.host.detach_all();
        let Self { ctl, mut dma, .. } = self;
        (*ctl).free(&mut dma, quiet);
        (dma, quiet)
    }
}

/// `n devices (k hubs), m inputs` for the dashboard.
pub fn describe(s: &Summary, inputs: u64) -> String {
    format!("{} dev ({} hub, {} kbd, {} mouse) {} input ev", s.devices, s.hubs, s.keyboards, s.mice, inputs)
}

type SingleDart = Dart<Regs, AppleDma, TimerClock>;

/// Multi-stream, optional dual-instance (`dart-llt` + `dart-blk`) DART domain for USB-C hosts.
/// Keeps every stream in `sid_mask` identically programmed across both instances on M4 (`t8132`),
/// while collapsing to a single instance and single SID on M1/M2/M3.
struct UsbHostDart {
    llt: SingleDart,
    blk: Option<SingleDart>,
    sid_mask: u32,
}

impl UsbHostDart {
    fn sids(&self) -> impl Iterator<Item = u16> {
        let mask = self.sid_mask;
        (0..32u16).filter(move |&s| (mask >> s) & 1 != 0)
    }
}

impl DartDomain for UsbHostDart {
    fn va_bits(&self) -> u8 {
        let llt_va = DartDomain::va_bits(&self.llt);
        self.blk.as_ref().map_or(llt_va, |b| llt_va.min(DartDomain::va_bits(b)))
    }
    fn num_sids(&self) -> u16 {
        let llt_n = self.llt.num_sids();
        self.blk.as_ref().map_or(llt_n, |b| llt_n.min(b.num_sids()))
    }
    fn enable_stream(&mut self, _sid: u16) -> Result<(), HalError> {
        for s in self.sids() {
            DartDomain::enable_stream(&mut self.llt, s)?;
            if let Some(blk) = self.blk.as_mut() {
                DartDomain::enable_stream(blk, s)?;
            }
        }
        Ok(())
    }
    fn disable_stream(&mut self, _sid: u16) -> Result<(), HalError> {
        let mut res = Ok(());
        for s in self.sids() {
            res = res.and(DartDomain::disable_stream(&mut self.llt, s));
            if let Some(blk) = self.blk.as_mut() {
                res = res.and(DartDomain::disable_stream(blk, s));
            }
        }
        res
    }
    fn map_pages(&mut self, _sid: u16, iova: u64, pa: u64, len: u64, prot: IoProt) -> Result<(), HalError> {
        let mut mapped_llt = 0u32;
        let mut mapped_blk = 0u32;
        let result = (|| {
            for s in self.sids() {
                DartDomain::map_pages(&mut self.llt, s, iova, pa, len, prot)?;
                mapped_llt |= 1u32 << s;
                if let Some(blk) = self.blk.as_mut() {
                    DartDomain::map_pages(blk, s, iova, pa, len, prot)?;
                    mapped_blk |= 1u32 << s;
                }
            }
            Ok(())
        })();
        if let Err(mut e) = result {
            // Complete rollback on both instances. An uncertain unmap must quarantine
            // the allocation even if the original failure was only out of memory.
            for s in self.sids() {
                if mapped_llt & (1 << s) != 0 && DartDomain::unmap_pages(&mut self.llt, s, iova, len).is_err() {
                    e = HalError::Io;
                }
                if let Some(blk) = self.blk.as_mut() {
                    if mapped_blk & (1 << s) != 0 && DartDomain::unmap_pages(blk, s, iova, len).is_err() {
                        e = HalError::Io;
                    }
                }
            }
            return Err(e);
        }
        Ok(())
    }
    fn unmap_pages(&mut self, _sid: u16, iova: u64, len: u64) -> Result<(), HalError> {
        let mut res = Ok(());
        for s in self.sids() {
            res = res.and(DartDomain::unmap_pages(&mut self.llt, s, iova, len));
            if let Some(blk) = self.blk.as_mut() {
                res = res.and(DartDomain::unmap_pages(blk, s, iova, len));
            }
        }
        res
    }
    fn take_fault(&self) -> Option<DartFault> {
        self.llt.take_fault().or_else(|| self.blk.as_ref().and_then(Dart::take_fault))
    }
}

type HostDma = ApplePciDmaAlloc<UsbHostDart, AppleDma>;

struct HostNode {
    dwc: (u64, u64),
    dart: (u64, u64),
    dart_blk: Option<(u64, u64)>,
    sid: u32,
    sid_mask: u32,
    vm_base: u64,
    ps: Option<u64>,
}

/// Resolves the full PMGR parent-first power chains (`pmgr_dev_id`, `dart_pmgr_id`, `phy_pmgr_id`)
/// for a non-DFU USB-C host port from iBoot's Apple Device Tree in reserved RAM, when available.
fn adt_usb_host_pmgr_chains(reserved: &[DtbMemRegion], dwc_base: u64) -> Vec<u64> {
    let mut regs = Vec::new();
    let adt = reserved.iter().find_map(|r| {
        if r.base & (PAGE_16K - 1) != 0 || r.size < PAGE_16K {
            return None;
        }
        let map_ram = |pa: u64, len: u64| {
            let direct = |at: u64| apple_mmu::translate(phys_to_virt(at)).is_some_and(|(f, _)| f == at);
            if direct(pa) && direct(pa + len - PAGE_16K) {
                Some(phys_to_virt(pa))
            } else {
                apple_mmu::map_mmio_16k(pa, len, PteFlags::KernelRw)
            }
        };
        let head = map_ram(r.base, PAGE_16K)?;
        // SAFETY: boot-time reserved RAM mapped read-only/WB.
        let first = unsafe { core::slice::from_raw_parts(head as *const u8, 40) };
        let w = |at: usize| u32::from_le_bytes([first[at], first[at + 1], first[at + 2], first[at + 3]]);
        let name = first[8..40].split(|&b| b == 0).next().unwrap_or_default();
        if !(1..=256).contains(&w(0)) || w(4) > 256 || name.is_empty() || !name.iter().all(u8::is_ascii_graphic) {
            return None;
        }
        let size = r.size & !(PAGE_16K - 1);
        let va = map_ram(r.base, size)?;
        (1..=size / PAGE_16K).find_map(|pages| {
            // SAFETY: within the mapped reserved ADT page run.
            let bytes = unsafe { core::slice::from_raw_parts(va as *const u8, (pages * PAGE_16K) as usize) };
            AdtView::parse(bytes).ok()
        })
    });
    let Some(adt) = adt else { return regs };
    let Ok(hw) = adt.summarize() else { return regs };
    let Some(port) = hw.usb_hosts.iter().flatten().find(|p| p.dwc3.base == dwc_base) else {
        return regs;
    };
    for id in [port.phy_pmgr_id, port.dart_pmgr_id, port.pmgr_dev_id].into_iter().flatten() {
        let mut chain = [0u64; 8];
        let n = adt.resolve_pmgr_chain(id, &mut chain);
        for &pa in &chain[..n] {
            if !regs.contains(&pa) {
                regs.push(pa);
            }
        }
    }
    regs
}

/// The interrupt lines the firmware's device tree gives the controller at `dwc_base`. Which of
/// them is the xHCI's is not on record: all are routed, and those that only fire for nothing
/// stay masked.
pub(super) fn adt_usb_host_lines(reserved: &[DtbMemRegion], dwc_base: u64) -> Vec<u32> {
    let mut lines = Vec::new();
    let Some(adt) = super::apple_gpu::find_adt(reserved) else { return lines };
    adt.walk(|n, p| {
        if !n.name.starts_with("usb-drd") || adt.translate_reg_with_ancestors(n, p, 0).is_none_or(|r| r.base != dwc_base) {
            return false;
        }
        lines = n.prop("interrupts").unwrap_or_default().chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        true
    });
    lines
}

/// A non-DFU USB-C port in host mode.
pub struct AppleUsbHost {
    pub base: u64,
    xhci: XhciHost<Regs, HostDma>,
}

impl AppleUsbHost {
    /// Every `makepad,apple-usb-host` port that comes up; the others are reported in `log`.
    pub fn probe_all(dtb: &DtbView, chip: u16, reserved: &[DtbMemRegion], log: &mut dyn core::fmt::Write) -> Vec<Self> {
        let mut nodes = Vec::new();
        dtb.find_node(|n| {
            if n.is_compatible("makepad,apple-usb-host") && n.is_enabled() {
                let ps = n.prop("apple,pmgr-ps-reg").and_then(|p| p.as_u64());
                let sid = n.prop("apple,dart-sid").and_then(|p| p.as_u32());
                let sid_mask = n.prop("apple,dart-sid-mask").and_then(|p| p.as_u32());
                let vm_base = n.prop("apple,dart-vm-base").and_then(|p| p.as_u64()).unwrap_or(0);
                if let (Some(dwc), Some(dart), Some(sid)) = (n.reg_by_name("dwc3"), n.reg_by_name("dart"), sid) {
                    let mask = sid_mask.unwrap_or_else(|| 1u32.checked_shl(sid).unwrap_or(0));
                    nodes.push(HostNode {
                        dwc,
                        dart,
                        dart_blk: n.reg_by_name("dart-blk"),
                        sid,
                        sid_mask: mask,
                        vm_base,
                        ps,
                    });
                }
            }
            false
        });
        let mut up = Vec::new();
        for (i, node) in nodes.into_iter().enumerate() {
            let base = node.dwc.0;
            let mask = node.sid_mask;
            let has_blk = node.dart_blk.is_some();
            let vm_base = node.vm_base;
            match Self::probe(i as u8 + FIRST_HOST_ID, &node, chip, reserved) {
                Ok(h) => {
                    let _ = writeln!(
                        log,
                        "[usb-host] USB-C xHCI at {base:#x} up (DART mask={mask:#x} blk={has_blk} vm_base={vm_base:#x})"
                    );
                    up.push(h);
                }
                Err(e) => {
                    let _ = writeln!(log, "[usb-host] USB-C port at {base:#x} offline: {e}");
                }
            }
        }
        up
    }

    fn probe(id: u8, node: &HostNode, chip: u16, reserved: &[DtbMemRegion]) -> Result<Self, String> {
        let (dwc_base, dwc_len) = node.dwc;
        let (dart_base, dart_len) = node.dart;
        if chip == 0x8132 {
            // Power parent-first ATC PHY + DART + DWC3 PMGR chains from iBoot's ADT before MMIO.
            let mut chains = adt_usb_host_pmgr_chains(reserved, dwc_base);
            if let Some(ps) = node.ps {
                if !chains.contains(&ps) {
                    chains.push(ps);
                }
            }
            for pa in chains {
                pmgr_power_on(pa)?;
            }
        } else if let Some(ps) = node.ps {
            pmgr_power_on(ps)?;
        }
        let len = u32::try_from(dwc_len).map_err(|_| "DWC3 window too large")?;
        if len < dwc3::GSNPSID + 4 {
            return Err("DWC3 window too short".into());
        }
        let regs = Regs::map(dwc_base, len)?;
        let snpsid = regs.read(dwc3::GSNPSID)?;
        if apple_hw::serror_pending() {
            return Err("SError pending after DWC3 probe".into());
        }
        if !dwc3::known_core(snpsid) {
            return Err(format!("DWC3 unpowered or unknown ({snpsid:#x})"));
        }
        // Host mode (port capability direction 1), the core out of soft reset.
        let gctl = regs.read(dwc3::GCTL)?;
        regs.write(dwc3::GCTL, (gctl & !(dwc3::GCTL_PRTCAPDIR | 1 << 11)) | 1 << 12)?;
        timer::delay_us(1000);

        let sid = u16::try_from(node.sid).map_err(|_| "invalid DART stream")?;
        if node.sid_mask == 0 {
            return Err("empty DART stream mask".into());
        }
        let dart_regs = Regs::map(dart_base, u32::try_from(dart_len.min(0x10000)).unwrap_or(0x10000))?;
        let _ = dart_regs.read(0)?; // guarded probe before Mmio trait accesses
        let llt = Dart::new(dart_regs, AppleDma, TimerClock, dart_gen(chip))
            .map_err(|e| format!("DART: {e:?}"))?;
        let blk = if let Some((blk_base, blk_len)) = node.dart_blk {
            let blk_regs = Regs::map(blk_base, u32::try_from(blk_len.min(0x10000)).unwrap_or(0x10000))?;
            let _ = blk_regs.read(0)?;
            Some(
                Dart::new(blk_regs, AppleDma, TimerClock, dart_gen(chip))
                    .map_err(|e| format!("DART-BLK: {e:?}"))?,
            )
        } else {
            None
        };
        if apple_hw::serror_pending() {
            let _ = regs.write(dwc3::GCTL, gctl);
            return Err("SError pending after DART init".into());
        }
        let mut dart = UsbHostDart { llt, blk, sid_mask: node.sid_mask };
        let max_sid = (31 - node.sid_mask.leading_zeros()) as u16;
        if max_sid >= dart.num_sids() || (chip != 0x8132 && sid == 0) {
            let _ = regs.write(dwc3::GCTL, gctl);
            return Err("DART stream out of range".into());
        }
        DartDomain::enable_stream(&mut dart, sid).map_err(|e| {
            let _ = regs.write(dwc3::GCTL, gctl);
            format!("DART stream mask {:#x}: {e:?}", node.sid_mask)
        })?;
        let va_bits = DartDomain::va_bits(&dart);
        let top = 1u64.checked_shl(u32::from(va_bits)).unwrap_or(u64::MAX);
        let pool = if node.vm_base != 0 {
            if node.vm_base >= top {
                let _ = DartDomain::disable_stream(&mut dart, sid);
                let _ = regs.write(dwc3::GCTL, gctl);
                return Err("DART vm-base exceeds VA width".into());
            }
            IovaPool::with_window(node.vm_base, top - node.vm_base)
        } else {
            IovaPool::new(va_bits)
        };
        let dma = ApplePciDmaAlloc::new(dart, AppleDma, sid, pool);
        // xHCI's capability registers start at the DWC3 window's base.
        let lines = adt_usb_host_lines(reserved, dwc_base);
        let _ = writeln!(apple_hw::LogWriter, "[usb-host] {dwc_base:#x} interrupts {lines:#x?}");
        let irq = DeviceIrq::new("USB-C xHCI", Engine::usb_host(usize::from(id - FIRST_HOST_ID)), lines);
        let xhci = XhciHost::start(regs, dma, id, irq).map_err(|e| {
            let _ = regs.write(dwc3::GCTL, gctl);
            format!("xHCI: {e:?}")
        })?;
        Ok(Self { base: dwc_base, xhci })
    }

    /// False once the controller stopped (or its DART faulted): the caller drops it.
    pub fn poll(&mut self) -> Result<bool, String> {
        if let Some(f) = self.xhci.dma.take_fault() {
            return Err(format!("DART fault {f:?}"));
        }
        Ok(self.xhci.poll())
    }

    pub fn status(&self) -> String {
        describe(&self.xhci.summary(), self.xhci.input_events)
    }

    pub fn drain_input_events(&mut self, out: &mut Vec<VirtioInputEvent>) {
        self.xhci.drain_input_events(out);
    }

    /// Halts the controller, then turns its DART stream(s) off when the halt was confirmed.
    pub fn stop(self) -> bool {
        let (mut dma, quiet) = self.xhci.stop();
        let sid = dma.sid();
        if quiet {
            let _ = DartDomain::disable_stream(dma.dart_mut(), sid);
        }
        quiet
    }
}
