//! Polled DWC3 device mode. The controller sees only IOVAs in the DART slab.
//! Each transfer owns its cache lines until XferComplete or synchronous cancellation.
//! Bring-up: PMGR domains (bottom-up), ATC fabric tunables, USB2 PHY wake, the PIPE handler on
//! the USB2-only dummy PHY, DWC3 reset, then the DART. Every step is logged to the boot log.
use crate::{
    arch,
    chainload::Boot,
    ota_rx::{After, Ctx, Receiver, Reply, Tx},
    dart_hw::{Dart, Registers, Result},
    log, spmi_hpm, trace::*,
    usb_phy::{self, delay_us, StartError, StartStage, UsbPlan},
    wdt,
};
use core::{arch::asm, fmt::Write};
use makepad_os_apple_core::{
    apple_boot_args::AppleBootArgs,
    apple_dart::{BOUNCE_IOVA, DMA_IOVA_BASE, EVENT_RING_IOVA, TRB_RING_IOVA},
    apple_dwc3::{self as usb, ControlBuffer, DepCommand, Dwc3Event, Ep0, GadgetOp, Trb, TrbKind, Usb2Speed},
};

const EVENT_BYTES: usize = 4096;
const TRB_STRIDE: usize = 512;
const IN_SIZE: usize = 32 * 1024;
const DSTS_HALTED: u32 = 1 << 22;
const EP_COUNT: usize = 6;
/// A second controller must never share the slab with a controller that may still master DMA.
pub const DMA_STOP_FAILED: &str = "USB startup rollback could not quiesce DMA";
/// Offsets in the DMA slab, relative to the selected DART IOVA base.
const EVENT_OFF: usize = (EVENT_RING_IOVA - DMA_IOVA_BASE) as usize;
const TRB_OFF: usize = (TRB_RING_IOVA - DMA_IOVA_BASE) as usize;
const BUF: [usize; EP_COUNT] = [(BOUNCE_IOVA - DMA_IOVA_BASE) as usize, 12288, 16384, 32768, 0, 0];
const CAPACITY: [usize; EP_COUNT] = [4096, 4096, 16384, IN_SIZE, 0, 0];
const GSBUSCFG0: u32 = 0xc100;
const GSBUSCFG1: u32 = 0xc104;
const GSTS: u32 = 0xc118;
const GSTS_BUSERRADDRVLD: u32 = 1 << 4;
const GBUSERRADDRLO: u32 = 0xc130;
const GBUSERRADDRHI: u32 = 0xc134;
const GHWPARAMS3: u32 = 0xc14c;
const GDBGFIFOSPACE: u32 = 0xc160;
const GDBGBMU: u32 = 0xc16c;
const GDBGLSPMUX: u32 = 0xc170;
const GDBGLSP: u32 = 0xc174;
const GUSB2PHYCFG0: u32 = 0xc200;
const GUSB2PHYCFG_ENBLSLPM: u32 = 1 << 8;
const GUSB2PHYCFG_SUSPHY: u32 = 1 << 6;
const GUSB3PIPECTL0: u32 = 0xc2c0;
const GUSB3PIPECTL_SUSPENDENABLE: u32 = 1 << 17;
const GCTL_CORESOFTRESET: u32 = 1 << 11;
const GCTL_DSBLCLKGTNG: u32 = 1 << 0;
/// `GUSB2PHYCFG0` / `GUSB3PIPECTL0` bit 31.
const PHYSOFTRST: u32 = 1 << 31;

/// Release global and PHY resets with clocks running before issuing the device soft reset.
fn reset_core(regs: Registers) -> Result<()> {
    let set_gctl = || -> Result<()> {
        let g = regs.read(usb::GCTL)?;
        regs.write(
            usb::GCTL,
            (g & !(GCTL_CORESOFTRESET | usb::GCTL_PRTCAPDIR)) | usb::GCTL_DEVICE | GCTL_DSBLCLKGTNG,
        )
    };
    let wake_phy = || -> Result<()> {
        regs.update(GUSB2PHYCFG0, GUSB2PHYCFG_SUSPHY | GUSB2PHYCFG_ENBLSLPM | PHYSOFTRST, 0)?;
        regs.update(GUSB3PIPECTL0, GUSB3PIPECTL_SUSPENDENABLE | PHYSOFTRST, 0)
    };
    if regs.read(usb::DCTL)? & usb::DCTL_RUN_STOP != 0 {
        regs.update(usb::DCTL, usb::DCTL_RUN_STOP, 0)?;
        if let Err(e) = regs.wait(usb::DSTS, DSTS_HALTED, DSTS_HALTED, "DWC3 halt timeout") {
            note!("{e}");
        }
    }
    set_gctl()?;
    wake_phy()?;
    delay_us(100);
    regs.update(usb::GCTL, GCTL_CORESOFTRESET, GCTL_CORESOFTRESET)?;
    regs.update(GUSB3PIPECTL0, PHYSOFTRST, PHYSOFTRST)?;
    regs.update(GUSB2PHYCFG0, PHYSOFTRST, PHYSOFTRST)?;
    delay_us(100_000);
    regs.update(GUSB3PIPECTL0, PHYSOFTRST, 0)?;
    regs.update(GUSB2PHYCFG0, PHYSOFTRST, 0)?;
    delay_us(100_000);
    set_gctl()?;
    delay_us(10_000);
    wake_phy()?;
    delay_us(100);
    regs.update(usb::DCTL, usb::DCTL_CSFTRST, usb::DCTL_CSFTRST)?;
    regs.wait_ticks(usb::DCTL, usb::DCTL_CSFTRST, 0, crate::timer_freq() / 2, "USB device reset/PHY timeout")?;
    delay_us(1000);
    set_gctl()?;
    wake_phy()?;
    delay_us(100);
    let dsts = regs.read(usb::DSTS).unwrap_or(u32::MAX);
    trace_word(W_DSTS_LIVE, dsts);
    note!("DWC3 reset: GCTL={:#x} GUSB2PHYCFG0={:#x} GUSB3PIPECTL0={:#x} DSTS={:#x}",
        regs.read(usb::GCTL).unwrap_or(u32::MAX), regs.read(GUSB2PHYCFG0).unwrap_or(u32::MAX),
        regs.read(GUSB3PIPECTL0).unwrap_or(u32::MAX), dsts);
    Ok(())
}

fn probe_id(regs: Registers, base: u64) -> core::result::Result<u32, StartError> {
    let before = arch::isr_el1();
    let start = arch::cntpct();
    let timeout = crate::timer_freq() / 10;
    let id = loop {
        let id = regs.read(usb::GSNPSID).map_err(|e| {
            trace_word(W_ISR, arch::isr_el1() as u32);
            StartStage::Dwc3Abort.error(e)
        })?;
        if (id != 0 && id != u32::MAX) || arch::cntpct().wrapping_sub(start) >= timeout {
            break id;
        }
        delay_us(1000);
    };
    let after = arch::isr_el1();
    trace_word(W_GSNPSID, id);
    trace_word(W_ISR, after as u32);
    note!("DWC3 {base:#x} GSNPSID={id:#x} ISR_EL1={after:#x} (A={})", (after >> 8) & 1);
    if id == 0 || id == u32::MAX {
        return Err(if (after & !before) & (1 << 8) != 0 {
            StartStage::Dwc3Abort.error("DWC3 SError (GSNPSID)")
        } else {
            StartStage::Dwc3IdZero.error("DWC3 unpowered (GSNPSID)")
        });
    }
    Ok(id)
}

fn dma(offset: usize) -> *mut u8 {
    unsafe { Dart::slab().add(offset) }
}
fn trb_offset(ep: usize) -> usize {
    TRB_OFF + ep * TRB_STRIDE
}
fn invalidate(offset: usize, len: usize) {
    let line = 4usize << ((arch::ctr_el0() >> 16) & 15);
    let start = dma(offset) as usize;
    for va in ((start & !(line - 1))..start + len).step_by(line) {
        unsafe { asm!("dc ivac, {}", in(reg) va, options(nostack)) };
    }
    arch::dsb();
}

#[derive(Clone, Copy)]
struct Transfer {
    length: usize,
    resource: u8,
}
struct Endpoints {
    iova_base: u64,
    regs: Registers,
    active: [Option<Transfer>; EP_COUNT],
    enabled: u32,
}
impl Endpoints {
    fn iova(&self, offset: usize) -> u64 { self.iova_base + offset as u64 }
    fn command(&self, c: DepCommand) -> Result<u32> {
        let [p2, p1, p0, cmd] = usb::depcmd_regs(c.ep);
        let busy = 1 << 10;
        self.regs.wait(cmd, busy, 0, "endpoint busy")?;
        self.regs.write(p2, c.par2)?;
        self.regs.write(p1, c.par1)?;
        self.regs.write(p0, c.par0)?;
        self.regs.write(cmd, c.cmd)?;
        let result = self.regs.wait(cmd, busy, 0, "endpoint command timeout")?;
        let status = (result >> 12) & 15;
        // USB reset can retire a transfer before its cancellation command.
        if status != 0 && !(c.cmd & 15 == 8 && status == 1) {
            note!("DWC3 ep={} cmd={:#x} rejected status={status}", c.ep, c.cmd);
            return Err("endpoint command rejected");
        }
        Ok(result)
    }
    fn transfer(&mut self, ep: u8, kind: TrbKind, n: usize, bytes: Option<&[u8]>) -> Result<()> {
        let i = usize::from(ep);
        if i >= EP_COUNT || n > CAPACITY[i] || self.active[i].is_some() {
            return Err("invalid or busy endpoint transfer");
        }
        if let Some(data) = bytes {
            if data.len() != n {
                return Err("invalid IN length");
            }
            unsafe {
                core::ptr::copy_nonoverlapping(data.as_ptr(), dma(BUF[i]), n);
            }
        }
        // Clean even for OUT: no dirty CPU line may overwrite later DMA.
        arch::clean_dcache(dma(BUF[i]) as usize, n);
        let trb = Trb::transfer(self.iova(BUF[i]), n as u32, kind).ok_or("invalid TRB length")?;
        let pos = trb_offset(i);
        unsafe {
            core::ptr::copy_nonoverlapping(trb.encode().as_ptr(), dma(pos), 16);
        }
        arch::clean_dcache(dma(pos) as usize, 16);
        let cmd = self.command(DepCommand::start_transfer(ep, self.iova(pos)))?;
        self.active[i] = Some(Transfer { length: n, resource: ((cmd >> 16) & 0x7f) as u8 });
        Ok(())
    }
    fn cancel(&mut self, first: usize) -> Result<()> {
        let mut cancelled = false;
        for ep in first..EP_COUNT {
            if let Some(t) = self.active[ep] {
                let cmd = DepCommand::end_transfer(ep as u8, t.resource).ok_or("invalid transfer resource")?;
                self.command(cmd)?;
                self.active[ep] = None;
                cancelled = true;
            }
        }
        if cancelled {
            delay_us(100); // DEPENDXFER (ForceRM) settle
        }
        Ok(())
    }
    fn op(&mut self, op: GadgetOp) -> Result<()> {
        match op {
            GadgetOp::Command(c) => self.command(c).map(|_| ()),
            GadgetOp::Address(a) => self.regs.update(usb::DCFG, 0x7f << 3, u32::from(a) << 3),
            GadgetOp::EnableEndpoints(mask) => {
                self.regs.write(usb::DALEPENA, mask)?;
                self.enabled = mask;
                Ok(())
            }
            GadgetOp::CancelTransfers => self.cancel(0),
            GadgetOp::CancelDataTransfers => self.cancel(2),
            GadgetOp::Transfer { ep, kind, data } => match data {
                ControlBuffer::In(data) => self.transfer(ep, kind, data.len(), Some(data)),
                ControlBuffer::Out(n) => {
                    let len =
                        if kind == TrbKind::ControlData { usize::from(n).next_multiple_of(64) } else { usize::from(n) };
                    self.transfer(ep, kind, len, None)
                }
            },
        }
    }
    fn complete(&mut self, ep: usize) -> Result<Option<(usize, u8)>> {
        let Some(t) = self.active.get(ep).copied().flatten() else {
            return Ok(None);
        };
        let pos = trb_offset(ep);
        invalidate(pos, 16);
        let bytes = unsafe { core::slice::from_raw_parts(dma(pos), 16) };
        let trb = Trb::decode(bytes).ok_or("invalid completed TRB")?;
        if trb.control & 1 != 0 {
            return Ok(None);
        } // stale completion after reset/cancel
        let actual = t.length.checked_sub(trb.residual() as usize).ok_or("invalid TRB residual")?;
        if ep == 3 && actual != t.length {
            return Err("incomplete USB bulk IN");
        }
        self.active[ep] = None;
        if ep & 1 == 0 {
            invalidate(BUF[ep], actual);
        }
        Ok(Some((actual, trb.status())))
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum FaultKind { None, Dart, EventCount, RingOverflow, EventAck, Event, Pump, Quiesce, Resync, Start }
pub type PollError = (FaultKind, &'static str);

pub struct Device<'a> {
    label: &'static str,
    boot: Option<&'a Boot<'a>>,
    adt: &'a [u8],
    chip: u32,
    dart: Dart,
    wdt: Option<Registers>,
    ap_wdt_ok: bool,
    eps: Endpoints,
    ep0: Ep0,
    rx: Receiver,
    tx: Tx,
    pending_reply: Option<Reply>,
    rx_start: usize,
    rx_end: usize,
    event_offset: usize,
    last_gevntcount: u16,
    snapshot_start: Option<u64>,
    pub history: History,
    usb2_phy: Option<Registers>,
    usb2_tunable: Option<(u32, u32, u32)>,
    pipehandler: Option<Registers>,
    pub halt_timeouts: u8,
    notice: Option<&'static str>,
    beat: Option<u64>,
    /// Boot-log bytes already sent to the open serial client.
    log_pos: usize,
    epoch: u32,
    fault_check: u64,
    /// Any bus reset, connection or EP0 traffic from a host so far.
    saw_host: bool,
    /// Any `MAKEPAD1` OTA frame bytes received on Bulk OUT (cancels standalone auto-boot).
    saw_ota: bool,
    /// Bits of the first UsbReset (1), ConnectDone (2) and SET_CONFIGURATION (4) already logged.
    logged: u8,
}
pub(super) struct DebugSnapshot {
    dsts: u32, gsts: u32, fifo: u32, bmu: u32,
    bus_err: [u32; 2],
    bus_cfg: [u32; 2],
}

impl<'a> Device<'a> {
    /// Brings the port up for the full protocol when `boot` is present, else telemetry only.
    pub fn start(
        plan: UsbPlan,
        boot: Option<&'a Boot<'a>>,
        adt: &'a [u8],
        chip: u32,
        wdt: Option<Registers>,
        ap_wdt_ok: bool,
        args: Option<&AppleBootArgs>,
        mut history: History,
    ) -> core::result::Result<Self, StartError> {
        note!("USB {}: DWC3 {:#x} DART {:#x}+{:#x} SIDs {:#b}", plan.label, plan.dwc3.base,
            plan.dart.base, plan.dart_blk.map_or(0, |d| d.base), plan.sid_mask);
        // Each attempt owns its readbacks, including when a later port stalls mid-start.
        history.begin_port(plan.dwc3.base);
        for (i, &pa) in plan.power[..plan.power_len].iter().enumerate() {
            usb_phy::power_on(pa, i, args)?;
        }
        spmi_hpm::observe_spmi_ro(&plan, args);
        let view = boot.map(|b| &b.adt);
        let lioa = usb_phy::apply_atc_tunables(&plan, view, args);
        let usb2_phy = usb_phy::wake_usb2_phy(&plan, args)?;
        let pipehandler = usb_phy::prepare_pipehandler(&plan, args)?;
        trace_milestone(StartStage::Dwc3Abort);
        let regs = Registers::map(plan.dwc3, usb::depcmd_regs(5)[3] + 4, args).map_err(|e| StartStage::MmuUnmapped.error(e))?;
        let id = probe_id(regs, plan.dwc3.base)?;
        if !usb::known_core(id) {
            note!("DWC3 core id not in the known list: trying it anyway");
        }
        trace_milestone(StartStage::Dwc3Reset);
        reset_core(regs).map_err(|e| {
            trace_word(W_DSTS_LIVE, regs.read(usb::DSTS).unwrap_or(u32::MAX));
            StartStage::Dwc3Reset.error(e)
        })?;
        trace_milestone(StartStage::Dart);
        if 4usize << ((arch::ctr_el0() >> 16) & 15) > TRB_STRIDE {
            return Err(StartStage::Dart.error("DMA cache line exceeds TRB stride"));
        }
        let dart = Dart::enable(plan.dart, plan.dart_blk, plan.sid_mask, plan.dart_vm_base, view, args, &mut history)?;
        let (llt_tcr, blk_tcr) = dart.tcr_readback();
        trace_word(W_FAB_TUNABLES, u32::from_le_bytes([lioa, dart.tunables_applied(), llt_tcr, blk_tcr]));
        let iova_base = dart.iova_base();
        let notice = match boot {
            Some(b) => b.refusal(),
            None => Some("USB telemetry-only: no kexec, no ADT"),
        };
        let mut dev = Self {
            label: plan.label,
            boot,
            adt,
            chip,
            dart,
            wdt,
            ap_wdt_ok,
            eps: Endpoints { iova_base, regs, active: [None; EP_COUNT], enabled: 0 },
            // Shared development VID and prototype PID.
            ep0: Ep0::new(0x1209, 0x0001),
            rx: Receiver::new(),
            tx: Tx::Idle,
            pending_reply: None,
            rx_start: 0,
            rx_end: 0,
            event_offset: 0,
            last_gevntcount: 0,
            snapshot_start: None,
            history,
            usb2_phy,
            usb2_tunable: plan.tunable,
            pipehandler,
            halt_timeouts: 0,
            notice,
            beat: None,
            log_pos: 0,
            epoch: arch::cntpct() as u32,
            fault_check: arch::cntpct(),
            saw_host: false,
            saw_ota: false,
            logged: 0,
        };
        trace_milestone(StartStage::EventsOrRun);
        if let Err(e) = dev.start_events() {
            trace_word(W_DSTS_LIVE, regs.read(usb::DSTS).unwrap_or(u32::MAX));
            if let Err(stop) = dev.quiesce() {
                note!("USB start failed: {e}, quiesce failed: {stop}");
                return Err(StartStage::EventsOrRun.error(DMA_STOP_FAILED));
            }
            return Err(StartStage::EventsOrRun.error(e));
        }
        if dev.history.run_dsts.is_none() { dev.snapshot_start = Some(dev.fault_check); }
        Ok(dev)
    }
    /// For a boot whose `boot_args` or ADT is unusable: only on an Apple core (`MIDR_EL1`
    /// implementer 0x61), with the frame kinds that need them refused.
    pub fn start_telemetry_only(
        plan: UsbPlan,
        chip: u32,
        wdt: Option<Registers>,
        ap_wdt_ok: bool,
        args: Option<&AppleBootArgs>,
        history: History,
    ) -> core::result::Result<Self, StartError> {
        if arch::midr_el1() >> 24 & 0xff != 0x61 {
            crate::fatal(format_args!("USB offline (no blind USB plan for this core)"));
        }
        Self::start(plan, None, &[], chip, wdt, ap_wdt_ok, args, history)
    }
    fn start_events(&mut self) -> Result<()> {
        let r = self.eps.regs;
        self.event_offset = 0;
        if r.read(GSTS)? & GSTS_BUSERRADDRVLD != 0 { r.write(GSTS, GSTS_BUSERRADDRVLD)?; }
        let ev = self.eps.iova(EVENT_OFF);
        r.write(usb::GEVNTADRLO, ev as u32)?;
        r.write(usb::GEVNTADRHI, (ev >> 32) as u32)?;
        r.write(usb::GEVNTSIZ, EVENT_BYTES as u32 | (1 << 31))?;
        let count = r.read(usb::GEVNTCOUNT)? & 0xfffc;
        if count != 0 {
            r.write(usb::GEVNTCOUNT, count)?;
        }
        r.update(usb::DCFG, 7 | (0x7f << 3), usb::DCFG_HS)?;
        r.write(usb::DEVTEN, 0x1f)?;
        let mut ok = Ok(());
        self.ep0.start(|op| {
            if ok.is_ok() {
                ok = self.eps.op(op);
            }
        });
        ok?;
        r.update(usb::DCTL, usb::DCTL_RUN_STOP, usb::DCTL_RUN_STOP)?;
        let dsts = r.wait(usb::DSTS, DSTS_HALTED, 0, "USB run/PHY timeout")?;
        trace_word(W_DSTS_START, dsts);
        self.snapshot();
        self.fault_check = arch::cntpct();
        Ok(())
    }
    fn halt(&mut self) -> Result<()> {
        let r = self.eps.regs;
        let mask = r.write(usb::DEVTEN, 0);
        // Halting retires the SETUP TRB. DEPENDXFER on EP0 in that phase is illegal.
        let first = if self.ep0.setup_armed() { 2 } else { 0 };
        let cancel = self.eps.cancel(first);
        let halt = r.update(usb::DCTL, usb::DCTL_RUN_STOP, 0).and_then(|_| {
            let start = arch::cntpct();
            let timeout = crate::timer_freq() / 2;
            loop {
                let count = r.read(usb::GEVNTCOUNT)? & 0xffff;
                if (4..=EVENT_BYTES as u32).contains(&count) && count % 4 == 0 {
                    r.write(usb::GEVNTCOUNT, count)?;
                }
                if r.read(usb::DSTS)? & DSTS_HALTED != 0 { return Ok(()); }
                if arch::cntpct().wrapping_sub(start) >= timeout { return Err("DWC3 halt timeout"); }
            }
        });
        self.eps.active = [None; EP_COUNT];
        mask?;
        cancel?;
        halt
    }
    pub fn quiesce(&mut self) -> Result<()> {
        let stopped = match self.halt() {
            Ok(()) => true,
            Err(e) => {
                self.halt_timeouts = self.halt_timeouts.saturating_add(1);
                self.snapshot_debug();
                note!("USB quiesce: {e}");
                self.pipehandler.is_some_and(|ph| usb_phy::clamp_dwc3(ph).is_ok())
            }
        };
        let flush = self.dart.disable_and_flush();
        if stopped && flush.is_ok() { Ok(()) } else { Err(DMA_STOP_FAILED) }
    }
    pub fn resync_usb2_phy(&mut self) -> Result<()> {
        let Some(phy) = self.usb2_phy else { return Ok(()) };
        let r = self.eps.regs;
        self.snapshot_debug();
        let halt = self.halt();
        if let Err(e) = halt {
            self.halt_timeouts = self.halt_timeouts.saturating_add(1);
            let gsts = self.snapshot_debug().gsts;
            note!("USB resync: {e} DSTS={:#x} GSTS={gsts:#x}; resetting core", r.read(usb::DSTS).unwrap_or(u32::MAX));
        }
        usb_phy::pulse_usb2_phy(phy, self.usb2_tunable)?;
        if halt.is_err() {
            reset_core(r)?;
        } else {
            r.update(GUSB2PHYCFG0, GUSB2PHYCFG_SUSPHY | GUSB2PHYCFG_ENBLSLPM | PHYSOFTRST, 0)?;
            delay_us(100);
        }
        self.start_events()
    }
    pub fn saw_host(&self) -> bool {
        self.saw_host
    }
    pub fn saw_ota_activity(&self) -> bool {
        self.saw_ota || self.rx.in_flight() || self.pending_reply.is_some()
    }
    pub fn configured(&self) -> bool {
        self.ep0.configuration == 1
    }
    pub fn trace_stats(&self, kind: FaultKind, resyncs: u8, switches: u8) {
        trace_word(W_POLL, kind as u32 | (u32::from(resyncs) << 8) | (u32::from(switches) << 16)
            | (u32::from(self.saw_host) << 24) | (u32::from(self.logged) << 25) | (u32::from(self.halt_timeouts.min(15)) << 28));
        trace_word(W_EVENTS, u32::from(self.history.popped) | (u32::from(self.last_gevntcount) << 16));
    }
    fn snapshot_debug(&mut self) -> DebugSnapshot {
        let r = self.eps.regs;
        let selected = |select, value, data| r.write(select, value).and_then(|_| r.read(data)).unwrap_or(u32::MAX);
        let space = |queue| selected(GDBGFIFOSPACE, queue, GDBGFIFOSPACE) >> 16;
        let status = r.read(GSTS);
        let [lo, hi] = [GBUSERRADDRLO, GBUSERRADDRHI].map(|off| r.read(off));
        if status.is_ok_and(|v| v & GSTS_BUSERRADDRVLD != 0) {
            if let (Ok(lo), Ok(hi)) = (lo, hi) { self.history.record_first_bus_error(lo, hi); }
        }
        let bus_err = self.history.bus_err.unwrap_or([lo.unwrap_or(u32::MAX), hi.unwrap_or(u32::MAX)]);
        if self.history.bus_err.is_none() {
            trace_word(W_GBUSERR_LO, bus_err[0]);
            trace_word(W_GBUSERR_HI, bus_err[1]);
        }
        let bus_cfg = [GSBUSCFG0, GSBUSCFG1].map(|off| r.read(off).unwrap_or(u32::MAX));
        trace_word(W_GSBUSCFG0, bus_cfg[0]);
        trace_word(W_GSBUSCFG1, bus_cfg[1]);
        let dsts = r.read(usb::DSTS).unwrap_or(u32::MAX);
        trace_word(W_DSTS_LIVE, dsts);
        let gsts = status.unwrap_or(u32::MAX);
        // FIFO_QUEUE_TYPE[8:5]: RxFIFO0 (1) and EventQ0 (7).
        let fifo = (space(0x20) << 16) | space(0xe0);
        let bmu = r.read(GDBGBMU).unwrap_or(u32::MAX);
        let lsp = selected(GDBGLSPMUX, 0, GDBGLSP);
        trace_word(W_GSTS, gsts);
        trace_word(W_GDBGFIFO, fifo);
        trace_word(W_GDBGBMU, bmu);
        trace_word(W_GDBGLSP, lsp);
        DebugSnapshot { dsts, gsts, fifo, bmu, bus_err, bus_cfg }
    }
    pub fn snapshot(&mut self) -> DebugSnapshot {
        let r = self.eps.regs;
        for (i, off) in [GHWPARAMS3, usb::GCTL, GUSB2PHYCFG0, GUSB3PIPECTL0, usb::DCFG].into_iter().enumerate() {
            trace_word(W_GHWPARAMS3 + i, r.read(off).unwrap_or(u32::MAX));
        }
        trace_word(W_DCTL, r.read(usb::DCTL).unwrap_or(u32::MAX));
        trace_word(W_ISR, arch::isr_el1() as u32);
        let (esr, elr) = if arch::current_el() == 2 { (arch::esr_el2(), arch::elr_el2()) } else { (arch::esr_el1(), arch::elr_el1()) };
        trace_word(W_ESR, esr as u32);
        trace_word(W_ELR, elr as u32);
        self.snapshot_debug()
    }
    pub fn log_status(&mut self) {
        self.snapshot();
        let r = self.eps.regs;
        note!("USB status: DSTS={:#x} DCTL={:#x} GEVNTCOUNT={} saw_host={} addr={} cfg={}",
            r.read(usb::DSTS).unwrap_or(u32::MAX), r.read(usb::DCTL).unwrap_or(u32::MAX),
            self.last_gevntcount, self.saw_host, self.ep0.address, self.ep0.configuration);
        if let Err(e) = self.dart.check_fault(&mut self.history) { note!("USB status: {e}"); }
    }
    pub fn take_notice(&mut self) -> Option<&'static str> {
        self.notice.take()
    }
    pub fn console_heartbeat(&mut self, secs: u64) {
        self.beat = Some(secs);
    }
    fn mps(&self) -> usize {
        if self.ep0.speed == Usb2Speed::High {
            512
        } else {
            64
        }
    }
    fn send(&mut self, bytes: &[u8], tx: Tx) -> Result<()> {
        self.eps.transfer(3, TrbKind::Normal, bytes.len(), Some(bytes))?;
        self.tx = tx;
        Ok(())
    }
    fn send_adt(&mut self, pos: usize) -> Result<()> {
        let end = (pos + IN_SIZE).min(self.adt.len());
        let next = if end < self.adt.len() || (end > pos && (end - pos) % self.mps() == 0) {
            Tx::Adt(end)
        } else {
            Tx::Console
        };
        self.send(&self.adt[pos..end], next)
    }
    fn in_complete(&mut self) -> Result<()> {
        match core::mem::replace(&mut self.tx, Tx::Idle) {
            Tx::Ack(After::Adt) => self.send_adt(0),
            Tx::Adt(pos) => self.send_adt(pos),
            Tx::Ack(After::Jump(h)) => {
                delay_us(5_000);
                self.quiesce()?;
                unsafe { h.enter() }
            }
            Tx::Ack(After::Reboot) => {
                delay_us(5_000);
                let r = self.wdt.ok_or("missing reset watchdog")?;
                crate::clear_pmu_before_reboot();
                wdt::reboot(r)
            }
            _ => Ok(()),
        }
    }
    fn event(&mut self, event: Dwc3Event) -> Result<()> {
        if matches!(event, Dwc3Event::UsbReset | Dwc3Event::ConnectDone | Dwc3Event::Complete { ep: 0..=1, .. }) {
            self.saw_host = true;
        }
        let first = match event {
            Dwc3Event::UsbReset => 1,
            Dwc3Event::ConnectDone => 2,
            _ => 0,
        };
        if self.logged & first == 0 && first != 0 {
            self.logged |= first;
            note!("USB host: first {}", if first == 1 { "bus reset" } else { "connect done" });
        }
        let mut received = [0; 64];
        let (mut length, mut status) = (0, 0);
        if let Dwc3Event::Complete { ep, status: flags, .. } = event {
            let Some((n, s)) = self.eps.complete(ep as usize)? else { return Ok(()) };
            if ep >= 2 && (s != 0 || flags & 1 != 0) {
                return Err("USB bulk transfer failed");
            }
            match ep {
                0 => {
                    if n > received.len() {
                        return Err("oversized control OUT");
                    }
                    unsafe {
                        core::ptr::copy_nonoverlapping(dma(BUF[0]), received.as_mut_ptr(), n);
                    }
                    length = n;
                }
                1 => {}
                2 => {
                    self.rx_start = 0;
                    self.rx_end = n;
                    return Ok(());
                }
                3 => return self.in_complete(),
                _ => return Ok(()),
            }
            status = s;
        }
        if event == Dwc3Event::ConnectDone {
            self.ep0.speed =
                Usb2Speed::from_dsts(self.eps.regs.read(usb::DSTS)?).ok_or("unsupported USB connection speed")?;
        }
        let mut ok = Ok(());
        let mut reset = false;
        let dtr = self.ep0.control_lines & 1;
        self.ep0.event(event, status, &received[..length], |op| {
            if matches!(op, GadgetOp::CancelDataTransfers | GadgetOp::CancelTransfers) {
                reset = true;
            }
            if ok.is_ok() {
                ok = self.eps.op(op);
            }
        });
        ok?;
        if self.configured() && self.logged & 4 == 0 {
            self.logged |= 4;
            note!("USB host: SET_CONFIGURATION(1) at address {}", self.ep0.address);
        }
        if !reset && dtr != 0 && self.ep0.control_lines & 1 == 0 {
            // A serial client can close halfway through a frame, without a bus reset.
            // Retire that client's DMA and framing state before a new open.
            self.eps.cancel(2)?;
            reset = true;
        }
        if reset {
            self.log_pos = 0;
            self.rx = Receiver::new();
            self.tx = Tx::Idle;
            self.pending_reply = None;
            self.rx_start = 0;
            self.rx_end = 0;
        }
        Ok(())
    }
    fn pump(&mut self) -> Result<()> {
        if self.ep0.configuration != 1 || self.eps.enabled & 0x0c != 0x0c { return Ok(()); }
        if matches!(self.tx, Tx::Idle) {
            if let Some(reply) = self.pending_reply.take() {
                return self.send(&reply.ack.to_bytes(), Tx::Ack(reply.after));
            }
        }
        // Only unsolicited console TX can overlap RX. A protocol reply owns its
        // handoff or ADT stream until IN completion, including time queued behind console TX.
        let rx_paused = self.pending_reply.is_some() || !matches!(self.tx, Tx::Idle | Tx::Console);
        if !rx_paused {
            if self.rx_start < self.rx_end {
                self.saw_ota = true;
                let bytes = unsafe { core::slice::from_raw_parts(dma(BUF[2] + self.rx_start), self.rx_end - self.rx_start) };
                let ctx = Ctx { boot: self.boot, chip: self.chip, has_wdt: self.wdt.is_some(),
                    ap_wdt_ok: self.ap_wdt_ok, epoch: self.epoch };
                let (used, reply) = self.rx.receive(bytes, &ctx, &mut self.notice);
                self.rx_start += used;
                if let Some(reply) = reply {
                    if matches!(self.tx, Tx::Idle) { return self.send(&reply.ack.to_bytes(), Tx::Ack(reply.after)); }
                    self.pending_reply = Some(reply);
                }
            }
            if self.rx_start == self.rx_end && self.eps.active[2].is_none() && self.pending_reply.is_none() {
                let mps = self.mps();
                let remaining = self.rx.payload_remaining();
                let arm = remaining.clamp(mps, CAPACITY[2]).next_multiple_of(mps);
                self.eps.transfer(2, TrbKind::Normal, arm, None)?;
            }
        }
        if !matches!(self.tx, Tx::Idle) || self.pending_reply.is_some() || self.rx.in_flight() { return Ok(()); }
        if self.ep0.control_lines & 1 != 0 && self.log_pos < log::len() {
            // The boot log first, whole, as soon as a client opens the port. A chunk is never
            // a whole number of packets, so every transfer ends in a short packet.
            let dst = unsafe { core::slice::from_raw_parts_mut(dma(BUF[3]), IN_SIZE) };
            let mut n = log::copy(self.log_pos, dst);
            if n % self.mps() == 0 {
                n -= 1;
            }
            self.log_pos += n;
            self.eps.transfer(3, TrbKind::Normal, n, None)?;
            self.tx = Tx::Console;
            return Ok(());
        }
        if self.ep0.control_lines & 1 != 0 {
            if let Some(sec) = self.beat.take() {
                let mut line = Line { bytes: [0; 96], used: 0 };
                writeln!(
                    line,
                    "MAKEPAD1 T{:04X} EL{} MMU={} heartbeat t={sec} s {}",
                    self.chip,
                    arch::current_el(),
                    arch::mmu_on() as u8,
                    self.label
                )
                .map_err(|_| "console format overflow")?;
                self.send(&line.bytes[..line.used], Tx::Console)?;
            }
        }
        Ok(())
    }
    fn snapshot_running(&mut self) {
        let r = self.eps.regs;
        let Ok(dctl) = r.read(usb::DCTL) else { return };
        if dctl & usb::DCTL_RUN_STOP == 0 { return; }
        let d1 = r.read(usb::DSTS).unwrap_or(u32::MAX);
        delay_us(1000);
        let d2 = r.read(usb::DSTS).unwrap_or(u32::MAX);
        self.history.record_run([d1, d2]);
        self.snapshot_start = None;
        self.log_xray();
    }
    pub fn log_xray(&mut self) {
        let DebugSnapshot { dsts, gsts, fifo, bmu, bus_err: [blo, bhi], bus_cfg: [b0, b1] } = self.snapshot();
        let (lerr, berr) = self.dart.raw_errors();
        note!("DWC3 xray: DSTS={dsts:#x} GSTS={gsts:#x} BERR={bhi:#x}_{blo:08x} BMU={bmu:#x} FIFO={fifo:#x} BUS={b0:#x}/{b1:#x} DERR={lerr:#x}/{berr:#x}");
    }
    pub fn poll(&mut self) -> core::result::Result<(), PollError> {
        let now = arch::cntpct();
        if now.wrapping_sub(self.fault_check) >= crate::timer_freq() {
            self.dart.check_fault(&mut self.history).map_err(|e| (FaultKind::Dart, e))?;
            if self.snapshot_start.is_some_and(|t| now.wrapping_sub(t) >= 3 * crate::timer_freq()) {
                self.snapshot_running();
            }
            self.fault_check = now;
        }
        let r = self.eps.regs;
        let count = r.read(usb::GEVNTCOUNT).map_err(|e| (FaultKind::EventCount, e))? & 0xffff;
        self.last_gevntcount = count as u16;
        if count as usize > EVENT_BYTES || count % 4 != 0 {
            return Err((FaultKind::RingOverflow, "USB event ring overflow"));
        }
        if count != 0 {
            let pos = self.event_offset;
            invalidate(EVENT_OFF + pos, 4);
            let word = unsafe { core::ptr::read_volatile(dma(EVENT_OFF + pos).cast::<u32>()) };
            self.event_offset = (pos + 4) % EVENT_BYTES;
            r.write(usb::GEVNTCOUNT, 4).map_err(|e| (FaultKind::EventAck, e))?;
            let word = u32::from_le(word);
            self.history.event(word);
            self.event(Dwc3Event::decode(word)).map_err(|e| (FaultKind::Event, e))?;
        }
        self.pump().map_err(|e| (FaultKind::Pump, e))
    }
}

struct Line {
    bytes: [u8; 96],
    used: usize,
}
impl core::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.used + s.len();
        self.bytes.get_mut(self.used..end).ok_or(core::fmt::Error)?.copy_from_slice(s.as_bytes());
        self.used = end;
        Ok(())
    }
}
