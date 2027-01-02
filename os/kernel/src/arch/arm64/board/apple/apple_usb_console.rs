//! Stage-2 CDC-ACM console on the firmware-selected USB-C device port.
use super::super::{apple_kexec::{Prepared, SmpKexecHandoff}, mm_heap, mmu::phys_to_virt, timer};
use super::apple_hw::{dma_sync, log_copy_from, Regs, Result};
use alloc::vec::Vec;
use core::mem::size_of;
use super::apple_m0_contract::{
    resolve_usb_dart_plan, UsbDartPlan, BUF_OFF, CAPACITY, EP_COUNT, EVENT_OFF, PING_CAP_HOTLOAD_OK,
    TRB_OFF, TRB_STRIDE,
};
use apple_dart::dart::{decode_fault, DartFault};
use makepad_os_apple_core::apple_dart::{self as dart, DartTables, DMA_SLAB_BYTES};
use makepad_os_apple_core::apple_dwc3::{self as usb, ControlBuffer, DepCommand, Dwc3Event, Ep0, GadgetOp, Trb, TrbKind, Usb2Speed};
use makepad_os_apple_core::apple_adt::MAX_FDT_SIZE;
use makepad_os_apple_core::apple_silicon::{ApplePlatformInfo, PAGE_SIZE_16K};
use makepad_os_apple_core::apple_trace::{Command, FRAME_MAX, REQUEST_MAX};
use makepad_os_core::dtb::{DtbMemRegion, DtbRegionList, DtbView};
use makepad_os_core::kernel_verify::KEXEC_MAX_BYTES;
use core::fmt::Write;
use makepad_os_core::abi::ota::{APPLE_COLD_RESCUE, APPLE_STAGE2_READY, APPLE_STORE_UPLOAD_MAX};
use makepad_os_core::ota::{OtaAck, OtaStatus, OtaStreamParser, ParseStep, PushKind, OTA_FLAG_EXPECT_ACK, STORE_PUT_MAX_BYTES};
use makepad_os_core::safe_hw::{poll_bounded, PollError};

const EVENT_BYTES: usize = 4096;
const DSTS_HALTED: u32 = 1 << 22;
const GCTL_CORESOFTRESET: u32 = 1 << 11;
const GCTL_DSBLCLKGTNG: u32 = 1;
const GUSB2PHYCFG0: u32 = 0xc200;
const GUSB3PIPECTL0: u32 = 0xc2c0;
const GUSB2PHYCFG_SUSPHY: u32 = 1 << 6;
const GUSB2PHYCFG_ENBLSLPM: u32 = 1 << 8;
const GUSB3PIPECTL_SUSPENDENABLE: u32 = 1 << 17;
const PHYSOFTRST: u32 = 1 << 31;
const GSTS: u32 = 0xc118;
const GSTS_BUSERRADDRVLD: u32 = 1 << 4;
/// Each allocation holds four contiguous 16 KiB DMA pages.
const DMA_ORDER: usize = mm_heap::order_for(DMA_SLAB_BYTES, PAGE_SIZE_16K);
const _: () = assert!(mm_heap::PAGE << DMA_ORDER == DMA_SLAB_BYTES && size_of::<DartTables>() == DMA_SLAB_BYTES);

/// Stage-1 already powered and tuned this port. Keep the PHY out of reset across CSFTRST.
fn warm_reset(regs: Regs) -> Result<()> {
    let set_gctl = || {
        let g = regs.read(usb::GCTL)?;
        regs.write(usb::GCTL, (g & !(GCTL_CORESOFTRESET | usb::GCTL_PRTCAPDIR)) | usb::GCTL_DEVICE | GCTL_DSBLCLKGTNG)
    };
    let wake_phy = || {
        regs.update(GUSB2PHYCFG0, GUSB2PHYCFG_SUSPHY | GUSB2PHYCFG_ENBLSLPM | PHYSOFTRST, 0)?;
        regs.update(GUSB3PIPECTL0, GUSB3PIPECTL_SUSPENDENABLE | PHYSOFTRST, 0)
    };
    if regs.read(usb::DCTL)? & usb::DCTL_RUN_STOP != 0 {
        regs.update(usb::DCTL, usb::DCTL_RUN_STOP, 0)?;
        regs.wait_ms(usb::DSTS, DSTS_HALTED, DSTS_HALTED, 500, "DWC3 halt timeout")?;
    }
    set_gctl()?;
    wake_phy()?;
    timer::delay_us(100);
    regs.update(usb::DCTL, usb::DCTL_CSFTRST, usb::DCTL_CSFTRST)?;
    regs.wait_ms(usb::DCTL, usb::DCTL_CSFTRST, 0, 500, "USB device reset/PHY timeout")?;
    timer::delay_us(1000);
    set_gctl()?;
    wake_phy()?;
    timer::delay_us(100);
    Ok(())
}

fn dart_width(r: Regs, max_sid: u8) -> Result<(u8, u8)> {
    let (pa, va) = dart::address_widths(r.read(dart::PARAMS3)?);
    if !(36..=48).contains(&pa) || !(32..=47).contains(&va) || (r.read(dart::PARAMS1)? >> 24) & 15 != 14
        || r.read(dart::PROTECT)? & 1 != 0 || u32::from(max_sid) >= (r.read(dart::PARAMS4)? & 0x1ff) {
        return Err("unsupported or locked DART");
    }
    Ok((pa, va))
}

fn sids(mask: u32) -> impl Iterator<Item = u8> { (0..32).filter(move |s| (mask >> s) & 1 != 0) }

fn flush_sid(r: Regs, sid: u8) -> Result<()> {
    r.wait(dart::TLB_CMD, dart::TLB_BUSY, 0, "DART TLB timeout")?;
    r.write(dart::TLB_CMD, dart::flush_sid(sid))?;
    r.wait(dart::TLB_CMD, dart::TLB_BUSY, 0, "DART TLB timeout").map(|_| ())
}

fn disable_sid(r: Regs, sid: u8) -> Result<()> {
    // All operations are attempted even if another register aborts during teardown.
    let disable = r.write(dart::DISABLE_STREAMS, 1 << sid);
    let tcr = r.write(dart::tcr(sid), 0);
    let ttbr = r.write(dart::ttbr(sid), 0);
    let stopped = match (r.read(dart::tcr(sid)), r.read(dart::ttbr(sid))) {
        (Ok(t), Ok(b)) if t & dart::TCR_MASK == 0 && b & dart::TTBR_READBACK_MASK == 0 => Ok(()),
        _ => Err("DART stream still active"),
    };
    disable.and(tcr).and(ttbr).and(stopped).and(flush_sid(r, sid))
}

#[derive(Clone, Copy)]
struct Transfer { length: usize, resource: u8 }
/// What follows an ACK once the host has it: `Text` is a `ReadPstore` reply's bytes.
enum After { Idle, Reboot, Kexec(Prepared), RamStore(KexecRx), Trace(Command), Text(Vec<u8>) }
/// `Text(bytes, sent)`: a `ReadPstore` reply streaming on bulk IN, `sent` bytes handed over.
enum Tx { Idle, Log, Ack(After), Text(Vec<u8>, usize) }

pub(in crate::arch::arm64) struct KexecRx { pa: u64, order: usize, len: usize }
impl KexecRx {
    pub(in crate::arch::arm64) fn new(len: usize) -> Option<Self> {
        let order = mm_heap::order_for(len, PAGE_SIZE_16K);
        let pa = mm_heap::alloc_frames(order)?;
        // The stream parser takes an initialized destination slice, including its unwritten tail.
        unsafe { core::ptr::write_bytes(phys_to_virt(pa) as *mut u8, 0, len); }
        Some(Self { pa, order, len })
    }
    pub(in crate::arch::arm64) fn pa(&self) -> u64 { self.pa }
    pub(in crate::arch::arm64) fn bytes(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(phys_to_virt(self.pa) as *mut u8, self.len) }
    }
    pub(in crate::arch::arm64) fn into_raw(self) -> (u64, usize, usize) {
        let b = core::mem::ManuallyDrop::new(self);
        (b.pa, b.order, b.len)
    }
}
impl Drop for KexecRx {
    fn drop(&mut self) { mm_heap::free_frames(self.pa, self.order); }
}

pub struct UsbConsole {
    // Stage-1 hands off one USB device port with one or two translation instances.
    regs: Regs, dart_llt: Regs, dart_blk: Option<Regs>, sid_mask: u32, iova_base: u64,
    tables: u64, slab: u64,
    active: [Option<Transfer>; EP_COUNT], enabled: u32, ep0: Ep0,
    // OTA framing on bulk OUT: refused payload bytes still to skip, unread bytes, what IN carries.
    parser: OtaStreamParser, discard: usize, seq: u32, rx: (usize, usize), tx: Tx,
    pending_reply: Option<(OtaAck, After)>, rejection: OtaStatus, kexec_rx: Option<KexecRx>,
    probe_rx: [u8; REQUEST_MAX],
    smp_handoff: Option<SmpKexecHandoff>,
    ram: DtbRegionList, reserved: DtbRegionList, fb: Option<DtbMemRegion>, pub kexec: Option<Prepared>,
    pub ram_store: Option<KexecRx>, pub flash_store: Option<KexecRx>, pub refresh_system: Option<KexecRx>,
    /// A received `StorePut`: one `/firmware/` or Bluetooth key for the mounted store, acknowledged by `finish_put`.
    pub store_put: Option<KexecRx>,
    log_pos: usize, announce: bool,
    event: usize, epoch: u32, capability: u32, fault_check: u64,
    pub fault: Option<DartFault>,
    /// A `Reboot` frame was acknowledged.
    pub reboot: bool,
    /// A host `Ping` arrived since the boot loop last took it.
    host_ota_contact: bool,
    dwc3_base: u64,
    /// The port's interrupt lines, for its owner under the scheduler. Empty: it stays polled.
    pub irq_lines: Vec<u32>,
    /// The event buffer raises the interrupt.
    irq_open: bool,
    /// Controller events taken so far. Wraps.
    events: u32,
}
impl UsbConsole {
    /// Brings the port named by the FDT up in device mode. Stage-1 left it powered and halted.
    pub fn probe(dtb: &DtbView, chip: u16, info: &ApplePlatformInfo, kexec_allowed: bool) -> Result<Self> {
        let UsbDartPlan { dwc3_base, dwc3_len, dart_llt_base, dart_blk_base, sid_mask, iova_base } = resolve_usb_dart_plan(dtb, chip)?;
        let max_sid = (31 - sid_mask.leading_zeros()) as u8; // resolver rejects empty masks
        let regs = Regs::map(dwc3_base, dwc3_len)?;
        if !usb::known_core(regs.read(usb::GSNPSID)?) { return Err("DWC3 unpowered or unknown"); }
        let len = dart::ttbr(max_sid) + 4;
        let dart_llt = Regs::map(dart_llt_base, len)?;
        let dart_blk = dart_blk_base.map(|b| Regs::map(b, len)).transpose()?;
        // Validate both instances before any path, including rollback, can write to them.
        let (llt_pa, llt_va) = dart_width(dart_llt, max_sid)?;
        let blk = dart_blk.map(|b| dart_width(b, max_sid).map(|(pa, va)| (b, pa, va))).transpose()?;
        let min_pa = blk.map_or(llt_pa, |(_, pa, _)| llt_pa.min(pa));
        let blk = blk.map(|(b, _, va)| (b, va));
        let tables = mm_heap::alloc_frames(DMA_ORDER).ok_or("no memory for DART tables")?;
        let Some(slab) = mm_heap::alloc_frames(DMA_ORDER) else {
            mm_heap::free_frames(tables, DMA_ORDER);
            return Err("no memory for the USB slab");
        };
        let dma_end = tables.saturating_add(size_of::<DartTables>() as u64).max(slab.saturating_add(DMA_SLAB_BYTES as u64));
        if dma_end > (1u64 << min_pa) {
            mm_heap::free_frames(slab, DMA_ORDER);
            mm_heap::free_frames(tables, DMA_ORDER);
            return Err("DMA frames exceed DART PA width");
        }
        let now = timer::counter();
        let mut dev = Self {
            regs, dart_llt, dart_blk, sid_mask, iova_base, tables, slab, active: [None; EP_COUNT], enabled: 0,
            // pid.codes' shared development VID and test PID for a private prototype.
            ep0: Ep0::new(0x1209, 0x0001),
            parser: OtaStreamParser::new(u32::MAX as usize), discard: 0, seq: 0, rx: (0, 0), tx: Tx::Idle, pending_reply: None, log_pos: 0, announce: false, event: 0,
            rejection: OtaStatus::UnsupportedKind, kexec_rx: None, kexec: None, ram_store: None, flash_store: None, smp_handoff: None,
            refresh_system: None, store_put: None,
            probe_rx: [0; REQUEST_MAX],
            ram: info.memory, reserved: info.reserved_memory, fb: info.simplefb.map(|f| DtbMemRegion { base: f.phys_base, size: f.size }),
            epoch: now as u32, capability: super::stage2_ping(chip, kexec_allowed),
            fault_check: now, fault: None, reboot: false, host_ota_contact: false,
            dwc3_base, irq_lines: Vec::new(), irq_open: false, events: 0,
        };
        let started = (|| {
            warm_reset(regs)?;
            dev.enable_dart(llt_va, blk)?;
            dev.start_events()
        })();
        if let Err(e) = started {
            dev.quiesce()?;
            return Err(e);
        }
        Ok(dev)
    }

    fn iova(&self, off: usize) -> u64 { self.iova_base + off as u64 }
    fn ptr(&self, off: usize) -> *mut u8 { (phys_to_virt(self.slab) + off as u64) as *mut u8 }
    fn sync(&self, off: usize, len: usize) { dma_sync(phys_to_virt(self.slab) + off as u64, len) }

    fn enable_dart(&self, llt_va: u8, blk: Option<(Regs, u8)>) -> Result<()> {
        let effective_va = blk.map_or(llt_va, |(_, va)| va.min(llt_va));
        if self.tables & 0x3fff != 0 || self.slab & 0x3fff != 0 {
            return Err("DMA memory not 16 KiB aligned");
        }
        // SAFETY: fresh frames of our own, 64 KiB aligned, reachable through the direct map.
        let t = unsafe { &mut *(phys_to_virt(self.tables) as *mut DartTables) };
        t.map_dma_slab_at(self.tables, self.slab, self.iova_base, effective_va).map_err(|_| "invalid DART table addresses")?;
        unsafe { core::ptr::write_bytes(self.ptr(0), 0, DMA_SLAB_BYTES) };
        dma_sync(phys_to_virt(self.tables), size_of::<DartTables>());
        self.sync(0, DMA_SLAB_BYTES);
        // probe rolls back both instances if installation fails at any step.
        for (r, va_bits) in [Some((self.dart_llt, llt_va)), blk].into_iter().flatten() {
            for sid in sids(self.sid_mask) { disable_sid(r, sid)?; }
            let errors = r.read(dart::ERROR)?;
            if errors != 0 { r.write(dart::ERROR, errors)?; }
            r.write(dart::ERROR_MASK, 0)?;
            let root = dart::ttbr_for_va_bits(self.tables, va_bits).map_err(|_| "invalid DART root")?;
            let mode = dart::tcr_for_va_bits(va_bits).map_err(|_| "invalid DART translation mode")?;
            for sid in sids(self.sid_mask) {
                r.write(dart::ttbr(sid), root)?;
                r.write(dart::tcr(sid), mode)?;
                if r.read(dart::tcr(sid))? & dart::TCR_MASK != mode || r.read(dart::ttbr(sid))? & dart::TTBR_READBACK_MASK != root {
                    return Err("DART rejected root or translate mode");
                }
                flush_sid(r, sid)?;
            }
            r.write(dart::ENABLE_STREAMS, self.sid_mask)?;
            if r.read(dart::ENABLE_STREAMS)? & self.sid_mask != self.sid_mask { return Err("DART stream enable failed"); }
            for sid in sids(self.sid_mask) { flush_sid(r, sid)?; }
        }
        Ok(())
    }

    fn dart_off(&self) -> Result<()> {
        let mut result = Ok(());
        for r in [Some(self.dart_llt), self.dart_blk].into_iter().flatten() {
            for sid in sids(self.sid_mask) { result = result.and(disable_sid(r, sid)); }
        }
        result
    }

    fn start_events(&mut self) -> Result<()> {
        let r = self.regs;
        if r.read(GSTS)? & GSTS_BUSERRADDRVLD != 0 { r.write(GSTS, GSTS_BUSERRADDRVLD)?; }
        let ev = self.iova(EVENT_OFF);
        r.write(usb::GEVNTADRLO, ev as u32)?;
        r.write(usb::GEVNTADRHI, (ev >> 32) as u32)?;
        r.write(usb::GEVNTSIZ, EVENT_BYTES as u32 | (1 << 31))?;
        let count = r.read(usb::GEVNTCOUNT)? & 0xfffc;
        if count != 0 {
            r.write(usb::GEVNTCOUNT, count)?;
        }
        r.update(usb::DCFG, 7 | (0x7f << 3), usb::DCFG_HS)?;
        r.write(usb::DEVTEN, 0x1f)?;
        let mut ep0 = core::mem::replace(&mut self.ep0, Ep0::new(0, 0));
        let mut ok = Ok(());
        ep0.start(|op| {
            if ok.is_ok() {
                ok = self.op(op);
            }
        });
        self.ep0 = ep0;
        ok?;
        r.update(usb::DCTL, usb::DCTL_RUN_STOP, usb::DCTL_RUN_STOP)?;
        r.wait_ms(usb::DSTS, DSTS_HALTED, 0, 500, "USB run/PHY timeout").map(|_| ())
    }

    /// Reads the port's interrupt lines from the firmware's device tree, before the scheduler.
    pub fn find_irq_lines(&mut self, reserved: &[DtbMemRegion]) {
        self.irq_lines = super::apple_usb_host::adt_usb_host_lines(reserved, self.dwc3_base);
    }

    /// Lets the event buffer raise its interrupt, or masks it as [`Self::start_events`] left it.
    /// Only `apple-house` opens it, once it runs: everybody before and after it polls.
    pub fn set_irq(&mut self, on: bool) -> Result<()> {
        if self.irq_open == on { return Ok(()); }
        // A failed write leaves the mask unknown, which the next closing has to settle.
        self.irq_open = true;
        self.regs.write(usb::GEVNTSIZ, EVENT_BYTES as u32 | u32::from(!on) << 31)?;
        self.regs.read(usb::GEVNTSIZ)?;
        self.irq_open = on;
        Ok(())
    }

    pub fn events(&self) -> u32 { self.events }

    /// The port is at rest, and only new log text gives it something to send.
    pub fn awaits_log(&self) -> bool {
        self.terminal_open() && matches!(self.tx, Tx::Idle) && self.pending_reply.is_none() && self.discard == 0 && self.parser.payload_remaining() == 0
    }

    /// Consumes the device. Frames can return to the allocator only after DMA has stopped.
    pub fn quiesce(mut self) -> Result<()> {
        let closed = self.set_irq(false);
        self.kexec_rx = None;
        self.flash_store = None;
        self.refresh_system = None;
        self.store_put = None;
        self.pending_reply = None;
        self.tx = Tx::Idle;
        self.kexec = None;
        self.ram_store = None;
        let r = self.regs;
        let mask = r.write(usb::DEVTEN, 0);
        let cancel = self.cancel(if self.ep0.setup_armed() { 2 } else { 0 });
        let stop = r.update(usb::DCTL, usb::DCTL_RUN_STOP, 0);
        let mut drain = Ok(());
        let halted = poll_bounded(timer::monotonic_ns, 500_000_000, 50_000_000, || {
            match r.read(usb::GEVNTCOUNT).map(|c| c & 0xffff) {
                Ok(0) => {}
                Ok(c) if c <= EVENT_BYTES as u32 && c % 4 == 0 => { drain = drain.and(r.write(usb::GEVNTCOUNT, c)); }
                _ => drain = Err("invalid USB event count on halt"),
            }
            let status = r.read(usb::DSTS).map_err(|_| PollError::BusFault)?;
            Ok((status & DSTS_HALTED != 0).then_some(()))
        }, core::hint::spin_loop);
        self.active.fill(None);
        let off = self.dart_off();
        if halted.is_err() || off.is_err() { return Err("USB DMA stop unconfirmed; frames retained"); }
        mm_heap::free_frames(self.slab, DMA_ORDER);
        mm_heap::free_frames(self.tables, DMA_ORDER);
        closed.and(mask).and(cancel).and(stop).and(drain)
    }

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
        // A bus reset can retire a transfer before its cancellation.
        if status != 0 && !(c.cmd & 15 == 8 && status == 1) {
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
            if data.len() != n { return Err("invalid USB IN length"); }
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr(BUF_OFF[i]), n) };
        }
        // Clean OUT buffers too: no dirty line may later land over device data.
        self.sync(BUF_OFF[i], n);
        let trb = Trb::transfer(self.iova(BUF_OFF[i]), n as u32, kind).ok_or("invalid TRB length")?;
        let pos = TRB_OFF + i * TRB_STRIDE;
        unsafe { core::ptr::copy_nonoverlapping(trb.encode().as_ptr(), self.ptr(pos), 16) };
        self.sync(pos, 16);
        let cmd = self.command(DepCommand::start_transfer(ep, self.iova(pos)))?;
        self.active[i] = Some(Transfer { length: n, resource: ((cmd >> 16) & 0x7f) as u8 });
        Ok(())
    }
    fn cancel(&mut self, first: usize) -> Result<()> {
        let mut result = Ok(());
        let mut cancelled = false;
        for ep in first..EP_COUNT {
            if let Some(t) = self.active[ep] {
                let cmd = DepCommand::end_transfer(ep as u8, t.resource).ok_or("invalid transfer resource");
                match cmd.and_then(|c| self.command(c)) {
                    Ok(_) => { self.active[ep] = None; cancelled = true; }
                    Err(e) => result = Err(e),
                }
            }
        }
        if cancelled { timer::delay_us(100); }
        result
    }
    fn op(&mut self, op: GadgetOp) -> Result<()> {
        match op {
            GadgetOp::Command(c) => self.command(c).map(|_| ()),
            GadgetOp::Address(a) => self.regs.update(usb::DCFG, 0x7f << 3, u32::from(a) << 3),
            GadgetOp::EnableEndpoints(mask) => {
                self.enabled = mask;
                self.regs.write(usb::DALEPENA, mask)
            }
            GadgetOp::CancelTransfers => self.cancel(0),
            GadgetOp::CancelDataTransfers => self.cancel(2),
            GadgetOp::Transfer { ep, kind, data: ControlBuffer::In(data) } => self.transfer(ep, kind, data.len(), Some(data)),
            GadgetOp::Transfer { ep, kind, data: ControlBuffer::Out(n) } => {
                let n = if kind == TrbKind::ControlData { usize::from(n).next_multiple_of(64) } else { usize::from(n) };
                self.transfer(ep, kind, n, None)
            }
        }
    }
    /// The finished transfer of `ep`: bytes moved and TRB status, None for a stale completion.
    fn complete(&mut self, ep: usize) -> Result<Option<(usize, u8)>> {
        let Some(t) = self.active.get(ep).copied().flatten() else { return Ok(None) };
        let pos = TRB_OFF + ep * TRB_STRIDE;
        self.sync(pos, 16);
        let trb = Trb::decode(unsafe { core::slice::from_raw_parts(self.ptr(pos), 16) }).ok_or("invalid completed TRB")?;
        if trb.control & 1 != 0 {
            return Ok(None);
        }
        let actual = t.length.checked_sub(trb.residual() as usize).ok_or("invalid TRB residual")?;
        if ep == 3 && actual != t.length { return Err("incomplete USB bulk IN"); }
        self.active[ep] = None;
        if ep & 1 == 0 {
            self.sync(BUF_OFF[ep], actual);
        }
        Ok(Some((actual, trb.status())))
    }

    fn event(&mut self, event: Dwc3Event) -> Result<()> {
        let mut received = [0u8; 64];
        let (mut length, mut status) = (0, 0);
        if let Dwc3Event::Complete { ep, status: flags, .. } = event {
            let Some((n, s)) = self.complete(ep as usize)? else { return Ok(()) };
            if ep >= 2 && (s != 0 || flags & 1 != 0) {
                return Err("USB bulk transfer failed");
            }
            match ep {
                0 => {
                    length = n.min(received.len());
                    unsafe { core::ptr::copy_nonoverlapping(self.ptr(BUF_OFF[0]), received.as_mut_ptr(), length) };
                }
                1 => {}
                2 => {
                    self.rx = (0, n);
                    return Ok(());
                }
                3 => {
                    match core::mem::replace(&mut self.tx, Tx::Idle) {
                        Tx::Ack(After::Reboot) => self.reboot = true,
                        Tx::Ack(After::Kexec(plan)) => self.kexec = Some(plan),
                        Tx::Ack(After::RamStore(blob)) => self.ram_store = Some(blob),
                        Tx::Ack(After::Text(text)) => self.tx = Tx::Text(text, 0),
                        Tx::Text(text, sent) if sent < text.len() => self.tx = Tx::Text(text, sent),
                        _ => {}
                    }
                    return Ok(());
                }
                _ => return Ok(()),
            }
            status = s;
        }
        if event == Dwc3Event::ConnectDone {
            self.ep0.speed = Usb2Speed::from_dsts(self.regs.read(usb::DSTS)?).ok_or("unsupported USB speed")?;
        }
        let dtr = self.ep0.control_lines & 1;
        let mut ep0 = core::mem::replace(&mut self.ep0, Ep0::new(0, 0));
        let (mut ok, mut reset) = (Ok(()), false);
        ep0.event(event, status, &received[..length], |op| {
            reset |= matches!(op, GadgetOp::CancelDataTransfers | GadgetOp::CancelTransfers);
            if ok.is_ok() {
                ok = self.op(op);
            }
        });
        self.ep0 = ep0;
        ok?;
        if dtr == 0 && self.terminal_open() {
            self.announce = true;
        }
        if !reset && dtr != 0 && self.ep0.control_lines & 1 == 0 {
            // A terminal closed mid-frame without a bus reset: retire its DMA and framing.
            self.cancel(2)?;
            reset = true;
        }
        if reset {
            self.kexec_rx = None;
            self.parser.reset();
            self.log_pos = 0;
            self.pending_reply = None;
            (self.discard, self.rx, self.tx) = (0, (0, 0), Tx::Idle);
        }
        Ok(())
    }

    fn accept_payload(&mut self, kind: Option<PushKind>, flags: u16, len: usize) -> core::result::Result<(), OtaStatus> {
        if flags & !OTA_FLAG_EXPECT_ACK != 0 {
            return Err(OtaStatus::BadPayload);
        }
        match kind {
            Some(PushKind::ProbeRpc | PushKind::ReadPstore) => {
                if len > REQUEST_MAX { return Err(OtaStatus::PayloadTooLarge); }
                Ok(())
            }
            Some(PushKind::KernelKexec) if self.capability & PING_CAP_HOTLOAD_OK != 0 => {
                if !(64..=KEXEC_MAX_BYTES + MAX_FDT_SIZE).contains(&len) {
                    return Err(OtaStatus::BadPayload);
                }
                self.kexec_rx = Some(KexecRx::new(len).ok_or(OtaStatus::OutOfMemory)?);
                Ok(())
            }
            Some(PushKind::GuestBlob) if self.capability & APPLE_COLD_RESCUE != 0 => {
                let _ = writeln!(super::apple_hw::LogWriter, "[usb-rescue] RAM boot needs a cold GPU; reboot to upload");
                Err(OtaStatus::UnsupportedKind)
            }
            Some(PushKind::RefreshSystem) if self.capability & APPLE_COLD_RESCUE != 0 => {
                let _ = writeln!(super::apple_hw::LogWriter, "[usb-rescue] refresh-system needs a cold GPU; cap={:#x}", self.capability);
                Err(OtaStatus::UnsupportedKind)
            }
            Some(PushKind::GuestBlob | PushKind::FlashStore | PushKind::RefreshSystem) => {
                if !(64..=APPLE_STORE_UPLOAD_MAX).contains(&len) {
                    return Err(OtaStatus::BadPayload);
                }
                self.kexec_rx = Some(KexecRx::new(len).ok_or(OtaStatus::OutOfMemory)?);
                Ok(())
            }
            Some(PushKind::StorePut) => {
                if !(5..=STORE_PUT_MAX_BYTES).contains(&len) {
                    return Err(OtaStatus::PayloadTooLarge);
                }
                self.kexec_rx = Some(KexecRx::new(len).ok_or(OtaStatus::OutOfMemory)?);
                Ok(())
            }
            _ => Err(OtaStatus::UnsupportedKind),
        }
    }

    pub fn upload_remaining(&self) -> usize { self.parser.payload_remaining() }

    pub fn receiving_blob(&self) -> bool {
        self.kexec_rx.is_some()
            || self.handoff_ready()
            || matches!(self.tx, Tx::Ack(After::Kexec(_) | After::RamStore(_) | After::Reboot))
            || matches!(self.pending_reply, Some((_, After::Kexec(_) | After::RamStore(_) | After::Reboot)))
    }

    fn handoff_ready(&self) -> bool {
        self.kexec.is_some() || self.ram_store.is_some() || self.flash_store.is_some() || self.refresh_system.is_some()
            || self.store_put.is_some() || self.reboot
    }

    pub fn set_ram_boot_available(&mut self, available: bool) {
        if available { self.capability &= !APPLE_COLD_RESCUE; } else { self.capability |= APPLE_COLD_RESCUE; }
    }

    /// Queue the flash verdict. After publication the machine must reboot even if the host
    /// closed its port before consuming the ACK.
    pub fn finish_flash(&mut self, status: OtaStatus, bytes: u32) {
        let ok = status == OtaStatus::Ok;
        let after = if ok { After::Reboot } else { After::Idle };
        self.pending_reply = Some((OtaAck::new(status, self.seq, self.epoch, bytes), after));
        if ok {
            let start = timer::counter();
            while !self.reboot && timer::counter().wrapping_sub(start) < timer::freq_hz() {
                if self.poll().is_err() || !self.terminal_open() { break; }
            }
        }
    }

    /// Acknowledges a `StorePut` once its key is in the store (or refused); the console stays up.
    pub fn finish_put(&mut self, status: OtaStatus, detail: u32) {
        self.pending_reply = Some((OtaAck::new(status, self.seq, self.epoch, detail), After::Idle));
    }

    pub fn configure_smp_kexec(&mut self, safe: bool, handoff: Option<SmpKexecHandoff>) {
        if safe {
            self.smp_handoff = handoff;
        } else {
            self.capability &= !PING_CAP_HOTLOAD_OK;
            self.smp_handoff = None;
        }
    }

    fn prepare_kexec(&mut self) -> (OtaStatus, u32, After) {
        if self.capability & PING_CAP_HOTLOAD_OK == 0 { return (OtaStatus::UnsupportedKind, 0, After::Idle); }
        let Some(staging) = self.kexec_rx.take() else { return (OtaStatus::BadPayload, 0, After::Idle) };
        match Prepared::new(staging, (self.capability >> 16) as u16,
            self.ram.as_slice(), self.reserved.as_slice(), self.fb, self.smp_handoff.as_ref()) {
            Ok(plan) => (OtaStatus::Ok, 0, After::Kexec(plan)),
            Err(msg) => {
                let _ = writeln!(super::apple_hw::LogWriter, "[kexec] refused: {msg}");
                (OtaStatus::BadPayload, 0, After::Idle)
            }
        }
    }

    /// The parser hashes accepted payload bytes directly into staging. Refused frames are
    /// drained opaquely so embedded magic cannot start a second request.
    fn receive(&mut self, bytes: &[u8]) -> (usize, Option<(OtaAck, After)>) {
        let mut used = 0;
        while used < bytes.len() {
            let step = if self.discard != 0 {
                let n = self.discard.min(bytes.len() - used);
                used += n;
                self.discard -= n;
                if self.discard != 0 { continue; }
                ParseStep::Error(self.rejection)
            } else if self.parser.payload_remaining() != 0 {
                let n = self.parser.payload_remaining().min(bytes.len() - used);
                let dst = match self.kexec_rx.as_mut() {
                    Some(staging) => staging.bytes(),
                    None => &mut self.probe_rx[..],
                };
                let step = self.parser.push_payload_chunk(&bytes[used..used + n], dst);
                used += n;
                step
            } else {
                used += 1;
                self.parser.push_header_byte(bytes[used - 1])
            };
            let (status, detail, after) = match step {
                ParseStep::NeedMore => continue,
                ParseStep::HeaderReady(h) => {
                    self.seq = h.seq;
                    if let Err(e) = self.accept_payload(h.push_kind(), h.flags, h.payload_len as usize) {
                        self.rejection = e;
                        self.discard = h.payload_len as usize;
                        self.parser.reset();
                    }
                    continue;
                }
                ParseStep::Error(e) => { self.kexec_rx = None; (e, 0, After::Idle) }
                ParseStep::FrameComplete(h) => {
                    self.seq = h.seq;
                    match h.push_kind() {
                        Some(PushKind::KernelKexec) if self.capability & PING_CAP_HOTLOAD_OK == 0 => (OtaStatus::UnsupportedKind, 0, After::Idle),
                        _ if h.flags & !OTA_FLAG_EXPECT_ACK != 0 => (OtaStatus::BadPayload, 0, After::Idle),
                        Some(PushKind::Ping) => {
                            self.host_ota_contact = true;
                            (OtaStatus::Ok, self.capability, After::Idle)
                        }
                        Some(PushKind::ProbeRpc) => match Command::parse(&self.probe_rx[..h.payload_len as usize]) {
                            Ok(cmd) => (OtaStatus::Ok, 0, After::Trace(cmd)),
                            Err(status) => (status, 0, After::Idle),
                        },
                        Some(PushKind::ReadPstore) => match super::apple_net_ota::read_pstore(&self.probe_rx[..h.payload_len as usize]) {
                            Ok(text) if text.is_empty() => (OtaStatus::Ok, 0, After::Idle),
                            Ok(text) => (OtaStatus::Ok, text.len() as u32, After::Text(text)),
                            Err(status) => (status, 0, After::Idle),
                        },
                        Some(PushKind::Reboot) => (OtaStatus::Ok, 0, After::Reboot),
                        Some(PushKind::KernelKexec) => self.prepare_kexec(),
                        Some(kind @ (PushKind::FlashStore | PushKind::RefreshSystem | PushKind::StorePut)) => {
                            if let Some(blob) = self.kexec_rx.take() {
                                // ACK only after the requested disk operation completes.
                                match kind {
                                    PushKind::RefreshSystem => self.refresh_system = Some(blob),
                                    PushKind::StorePut => self.store_put = Some(blob),
                                    _ => self.flash_store = Some(blob),
                                }
                                return (used, None);
                            }
                            (OtaStatus::BadPayload, 0, After::Idle)
                        }
                        Some(PushKind::GuestBlob) => {
                            match self.kexec_rx.take() {
                                Some(blob) => (OtaStatus::Ok, blob.len as u32, After::RamStore(blob)),
                                None => (OtaStatus::BadPayload, 0, After::Idle),
                            }
                        }
                        _ => (OtaStatus::UnsupportedKind, 0, After::Idle),
                    }
                }
            };
            return (used, Some((OtaAck::new(status, self.seq, self.epoch, detail), after)));
        }
        (used, None)
    }

    fn mps(&self) -> usize { if self.high_speed() { 512 } else { 64 } }
    pub fn configured(&self) -> bool { self.ep0.configuration == 1 }
    pub fn terminal_open(&self) -> bool { self.configured() && self.ep0.control_lines & 1 != 0 }
    pub fn take_host_ota_contact(&mut self) -> bool { core::mem::replace(&mut self.host_ota_contact, false) }
    pub fn high_speed(&self) -> bool { self.ep0.speed == Usb2Speed::High }

    fn send_reply(&mut self, ack: OtaAck, after: After) -> Result<()> {
        if let After::Trace(cmd) = after {
            let mut frame = [0; FRAME_MAX];
            let n = super::apple_trace::TRACE.reply(cmd, timer::monotonic_ns(), ack, self.mps(), &mut frame);
            self.transfer(3, TrbKind::Normal, n, Some(&frame[..n]))?;
            self.tx = Tx::Ack(After::Idle);
            return Ok(());
        }
        let bytes = ack.to_bytes();
        self.transfer(3, TrbKind::Normal, bytes.len(), Some(&bytes))?;
        self.tx = Tx::Ack(after);
        Ok(())
    }

    fn pump(&mut self) -> Result<()> {
        if !self.configured() || self.enabled & 0x0c != 0x0c { return Ok(()); }
        if matches!(self.tx, Tx::Idle) {
            if let Some((ack, after)) = self.pending_reply.take() { return self.send_reply(ack, after); }
        }
        if matches!(self.tx, Tx::Text(..)) { return self.send_text(); }
        let rx_paused = self.pending_reply.is_some() || !matches!(self.tx, Tx::Idle | Tx::Log);
        if !rx_paused {
            if self.rx.0 < self.rx.1 {
                // The completed OUT buffer belongs to the CPU until transfer(2, ...) below.
                let bytes = unsafe { core::slice::from_raw_parts(self.ptr(BUF_OFF[2] + self.rx.0), self.rx.1 - self.rx.0) };
                let (used, reply) = self.receive(bytes);
                self.rx.0 += used;
                if self.flash_store.is_some() || self.refresh_system.is_some() || self.store_put.is_some() { return Ok(()); }
                if let Some((ack, after)) = reply {
                    if matches!(self.tx, Tx::Idle) { return self.send_reply(ack, after); }
                    self.pending_reply = Some((ack, after));
                }
            }
            if self.rx.0 == self.rx.1 && self.active[2].is_none() && self.pending_reply.is_none() {
                let mps = self.mps();
                let rem = self.parser.payload_remaining().max(self.discard);
                let arm = rem.clamp(mps, CAPACITY[2]).next_multiple_of(mps);
                self.transfer(2, TrbKind::Normal, arm, None)?;
            }
        }
        if matches!(self.tx, Tx::Idle) && self.pending_reply.is_none() && self.discard == 0 && self.parser.payload_remaining() == 0 && self.terminal_open() {
            if self.announce {
                self.transfer(3, TrbKind::Normal, APPLE_STAGE2_READY.len(), Some(APPLE_STAGE2_READY))?;
                self.announce = false;
                self.tx = Tx::Log;
                return Ok(());
            }
            self.send_log()?;
        }
        Ok(())
    }

    fn send_log(&mut self) -> Result<bool> {
        let mut chunk = [0u8; 2047];
        let (n, next) = log_copy_from(self.log_pos, &mut chunk, self.mps());
        if n == 0 { return Ok(false); }
        self.transfer(3, TrbKind::Normal, n, Some(&chunk[..n]))?;
        self.log_pos = next;
        self.tx = Tx::Log;
        Ok(true)
    }

    /// The next piece of a `ReadPstore` reply. Each piece ends in a short packet, so the
    /// host's read returns at the reply's end without a zero-length packet.
    fn send_text(&mut self) -> Result<()> {
        if self.active[3].is_some() { return Ok(()); }
        let mps = self.mps();
        let Tx::Text(text, sent) = core::mem::replace(&mut self.tx, Tx::Idle) else { return Ok(()) };
        let mut n = (text.len() - sent).min(CAPACITY[3]);
        if n > 1 && n % mps == 0 { n -= 1; }
        self.transfer(3, TrbKind::Normal, n, Some(&text[sent..sent + n]))?;
        self.tx = Tx::Text(text, sent + n);
        Ok(())
    }

    /// Terminal TX only. Never parse new uploads or drop a pending handoff while
    /// the faulting thread may hold the heap, page tables or store.
    pub fn flush_fatal_log(&mut self, cursor: Option<usize>) {
        let _ = self.set_irq(false);
        if !self.terminal_open() { return; }
        if matches!(self.tx, Tx::Text(..) | Tx::Ack(After::Text(_))) {
            // The log replaces an unfinished reply; leaked, not freed, as the heap may be held.
            core::mem::forget(core::mem::replace(&mut self.tx, Tx::Idle));
        }
        if let Some(pos) = cursor { self.log_pos = pos; }
        let _ = poll_bounded(timer::monotonic_ns, 250_000_000, 25_000_000, || {
            if self.active[3].is_none() {
                if !matches!(self.tx, Tx::Idle | Tx::Log) || self.send_log() != Ok(true) { return Ok(Some(())); }
            }
            if let Some(Dwc3Event::Complete { ep: 3, .. }) = self.next_event().map_err(|_| PollError::BusFault)? {
                self.complete(3).map_err(|_| PollError::BusFault)?;
                if matches!(self.tx, Tx::Log) { self.tx = Tx::Idle; }
            }
            Ok(None)
        }, core::hint::spin_loop);
    }

    /// Handles every pending controller event, then moves console and OTA bytes. An upload is
    /// followed for a slice of 50 ms.
    pub fn poll(&mut self) -> Result<()> {
        self.check_faults()?;
        // Expiring a service slice leaves the upload intact for the next dispatch.
        poll_bounded(timer::monotonic_ns, 50_000_000, 5_000_000, || {
            if let Err(e) = self.pass() { return Ok(Some(Err(e))); }
            Ok((self.handoff_ready() || self.kexec_rx.is_none()).then_some(Ok(())))
        }, core::hint::spin_loop).unwrap_or(Ok(()))
    }

    /// [`Self::poll`] for a caller that sleeps until the port's interrupt: one pass. Whatever the
    /// pass started ends in an event.
    pub fn poll_once(&mut self) -> Result<()> {
        self.check_faults()?;
        self.pass()
    }

    fn pass(&mut self) -> Result<()> {
        self.drain_events()?;
        if self.handoff_ready() { return Ok(()); }
        self.pump()
    }

    fn check_faults(&mut self) -> Result<()> {
        let now = timer::counter();
        if now.wrapping_sub(self.fault_check) >= timer::freq_hz() {
            self.fault_check = now;
            for r in [Some(self.dart_llt), self.dart_blk].into_iter().flatten() {
                let status = r.read(dart::ERROR)?;
                if status & (1 << 31) == 0 { continue; }
                let sid = (status >> 20) & 0xff;
                if sid < 32 && (self.sid_mask >> sid) & 1 != 0 {
                    let iova = u64::from(r.read(dart::ERROR_ADDR_LO)?) | u64::from(r.read(dart::ERROR_ADDR_HI)?) << 32;
                    self.fault = decode_fault(apple_dart::DartGen::T8110, status, iova);
                    return Err("USB DART translation fault");
                }
                r.write(dart::ERROR, status)?;
            }
        }
        Ok(())
    }

    fn drain_events(&mut self) -> Result<()> {
        for _ in 0..EVENT_BYTES / 4 {
            if self.handoff_ready() { break; }
            let Some(event) = self.next_event()? else { break };
            self.event(event)?;
        }
        Ok(())
    }

    fn next_event(&mut self) -> Result<Option<Dwc3Event>> {
        let count = self.regs.read(usb::GEVNTCOUNT)? & 0xffff;
        if count as usize > EVENT_BYTES || count % 4 != 0 {
            return Err("USB event ring overflow");
        }
        if count == 0 { return Ok(None); }
        let pos = self.event;
        self.sync(EVENT_OFF + pos, 4);
        let word = unsafe { core::ptr::read_volatile(self.ptr(EVENT_OFF + pos).cast::<u32>()) };
        self.event = (pos + 4) % EVENT_BYTES;
        self.regs.write(usb::GEVNTCOUNT, 4)?;
        self.events = self.events.wrapping_add(1);
        Ok(Some(Dwc3Event::decode(u32::from_le(word))))
    }
}
