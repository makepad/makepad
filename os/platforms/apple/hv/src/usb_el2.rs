//! Polled EL2 DWC3 + T8110 DART USB-C CDC-ACM transport (`MAKEPAD1`).
//!
//! Runs with EL2 Stage-1 identity MMU enabled (VA == PA) using guarded MMIO accessors so
//! `Ping`, `Reboot`, self-hotload `KernelKexec`, console logging, and `PushKind::ProbeRpc`
//! remain continuously available without ever rebooting the Mac.
use crate::entry;
use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use makepad_os_core::{
    dtb::DtbMemRegion,
    kernel_verify::KEXEC_MAX_BYTES,
    ota::{OtaAck, OtaHeader, OtaStatus, OtaStreamParser, ParseStep, PushKind, OTA_FLAG_EXPECT_ACK},
};
use makepad_os_apple_core::hv_wire::HV_MAX_PAYLOAD;
use makepad_os_apple_core::{
    apple_dart::{self as dart, DartTables, DMA_SLAB_BYTES, T8132_USB_VM_BASE},
    apple_dwc3::{self as usb, ControlBuffer, DepCommand, Dwc3Event, Ep0, GadgetOp, Trb, TrbKind, Usb2Speed},
};

const EVENT_BYTES: usize = 4096;
const TRB_OFF: usize = 4096;
const TRB_STRIDE: usize = 512;
const EP_COUNT: usize = 6;
const BUF_OFF: [usize; EP_COUNT] = [8192, 12288, 16384, 32768, 0, 0];
const CAPACITY: [usize; EP_COUNT] = [4096, 4096, 16384, 32768, 0, 0];

const DSTS_HALTED: u32 = 1 << 22;
const GCTL_CORESOFTRESET: u32 = 1 << 11;
const GCTL_DSBLCLKGTNG: u32 = 1;
const GUSB2PHYCFG0: u32 = 0xc200;
const GUSB3PIPECTL0: u32 = 0xc2c0;
const GUSB2PHYCFG_SUSPHY: u32 = 1 << 6;
const GUSB2PHYCFG_ENBLSLPM: u32 = 1 << 8;
const GUSB3PIPECTL_SUSPENDENABLE: u32 = 1 << 17;
const PHYSOFTRST: u32 = 1 << 31;

const PING_CAP_HOTLOAD_OK: u32 = 1 << 3;
const PING_CAP_REPORTED: u32 = 1 << 4;
const PING_CAP_AP_WDT_OK: u32 = 1 << 5;
const PING_CAP_APPLE_HV: u32 = 1 << 6;

#[repr(C, align(16384))]
struct DmaSlab([u8; DMA_SLAB_BYTES]);

struct Racy<T>(UnsafeCell<T>);
unsafe impl<T> Sync for Racy<T> {}

static USB_TABLES: Racy<DartTables> = Racy(UnsafeCell::new(DartTables::EMPTY));
static USB_SLAB: Racy<DmaSlab> = Racy(UnsafeCell::new(DmaSlab([0; DMA_SLAB_BYTES])));
static RPC_RX_BUF: Racy<[u8; HV_MAX_PAYLOAD + 64]> = Racy(UnsafeCell::new([0; HV_MAX_PAYLOAD + 64]));
static RPC_TX_BUF: Racy<[u8; HV_MAX_PAYLOAD + 64]> = Racy(UnsafeCell::new([0; HV_MAX_PAYLOAD + 64]));

/// Ring buffer for EL2 diagnostic text streamed over USB-C CDC when idle.
const LOG_CAP: usize = 16384;
struct LogRing {
    buf: [u8; LOG_CAP],
    head: usize,
}
static LOG: Racy<LogRing> = Racy(UnsafeCell::new(LogRing { buf: [0; LOG_CAP], head: 0 }));

pub fn log_line(s: &str) {
    let _g = crate::smp::TRACE_LOCK.lock();
    // SAFETY: serialized by `TRACE_LOCK`.
    let ring = unsafe { &mut *LOG.0.get() };
    for &b in s.as_bytes() {
        ring.buf[ring.head % LOG_CAP] = b;
        ring.head = ring.head.wrapping_add(1);
    }
    ring.buf[ring.head % LOG_CAP] = b'\n';
    ring.head = ring.head.wrapping_add(1);
}

#[macro_export]
macro_rules! hv_log {
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        let mut line = $crate::usb_el2::LineBuf::new();
        let _ = write!(line, $($arg)*);
        $crate::usb_el2::log_line(line.as_str());
        $crate::watch::emit_trace_record(makepad_os_apple_core::hv_wire::TraceRecord::Console {
            ts_ticks: $crate::entry::cntpct(),
            bytes: line.as_bytes(),
        });
    }};
}

pub struct LineBuf {
    buf: [u8; 200],
    len: usize,
}

impl LineBuf {
    pub const fn new() -> Self {
        Self { buf: [0; 200], len: 0 }
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl Write for LineBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let take = (self.buf.len() - self.len).min(s.len());
        self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

fn log_copy(from: usize, out: &mut [u8], max_n: usize) -> (usize, usize) {
    let _g = crate::smp::TRACE_LOCK.lock();
    // SAFETY: serialized by `TRACE_LOCK`.
    let ring = unsafe { &*LOG.0.get() };
    let head = ring.head;
    let start = if head.wrapping_sub(from) > LOG_CAP { head.wrapping_sub(LOG_CAP) } else { from };
    let avail = head.wrapping_sub(start).min(out.len()).min(max_n);
    for (i, dst) in out[..avail].iter_mut().enumerate() {
        *dst = ring.buf[start.wrapping_add(i) % LOG_CAP];
    }
    (avail, start.wrapping_add(avail))
}

fn delay_us(us: u64) {
    let ticks = (entry::cntfrq().saturating_mul(us)) / 1_000_000;
    let start = entry::cntpct();
    while entry::cntpct().wrapping_sub(start) < ticks {
        core::hint::spin_loop();
    }
}

#[derive(Clone, Copy)]
pub struct MmioWin {
    pub base: u64,
    pub size: u64,
}

impl MmioWin {
    pub fn read(self, off: u32) -> Result<u32, &'static str> {
        if u64::from(off) + 4 > self.size {
            return Err("MMIO offset out of range");
        }
        entry::guarded_read(self.base + u64::from(off), 4)
            .map(|v| v as u32)
            .ok_or("MMIO read aborted")
    }
    pub fn write(self, off: u32, val: u32) -> Result<(), &'static str> {
        if u64::from(off) + 4 > self.size {
            return Err("MMIO offset out of range");
        }
        if entry::guarded_write(self.base + u64::from(off), 4, u64::from(val)) {
            Ok(())
        } else {
            Err("MMIO write aborted")
        }
    }
    pub fn update(self, off: u32, mask: u32, val: u32) -> Result<(), &'static str> {
        self.write(off, (self.read(off)? & !mask) | val)
    }
    pub fn wait_ms(self, off: u32, mask: u32, expect: u32, ms: u64, err: &'static str) -> Result<u32, &'static str> {
        let ticks = (entry::cntfrq().saturating_mul(ms)) / 1000;
        let start = entry::cntpct();
        loop {
            let v = self.read(off)?;
            if v & mask == expect {
                return Ok(v);
            }
            if entry::cntpct().wrapping_sub(start) >= ticks {
                return Err(err);
            }
            core::hint::spin_loop();
        }
    }
}

pub struct UsbHwConfig {
    pub dwc3: DtbMemRegion,
    pub dart_llt: DtbMemRegion,
    pub dart_blk: Option<DtbMemRegion>,
    pub sid_mask: u32,
    pub iova_base: u64,
    pub chip_id: u16,
    pub ap_wdt_ok: bool,
    pub kexec_staging: Option<DtbMemRegion>,
    pub guest_blob_staging: Option<DtbMemRegion>,
}

#[derive(Clone, Copy)]
struct Transfer {
    length: usize,
    resource: u8,
}

enum After {
    Idle,
    Reboot,
    Kexec { pa: u64, len: usize },
    GuestBlob { pa: u64, len: usize },
    RpcReply(usize),
}

enum Tx {
    Idle,
    Log,
    Ack(After),
    RpcBody { sent: usize, total: usize },
}

enum RxTarget {
    None,
    Rpc(usize),
    Kexec { pa: u64, len: usize },
    GuestBlob { pa: u64, len: usize },
}

pub struct HvUsb {
    regs: MmioWin,
    dart_llt: MmioWin,
    dart_blk: Option<MmioWin>,
    sid_mask: u32,
    iova_base: u64,
    tables_pa: u64,
    slab_pa: u64,
    active: [Option<Transfer>; EP_COUNT],
    enabled: u32,
    ep0: Ep0,
    parser: OtaStreamParser,
    discard: usize,
    rejection: OtaStatus,
    seq: u32,
    rx: (usize, usize),
    rx_target: RxTarget,
    tx: Tx,
    pending_reply: Option<(OtaAck, After)>,
    log_pos: usize,
    event: usize,
    epoch: u32,
    capability: u32,
    kexec_staging: Option<DtbMemRegion>,
    guest_blob_staging: Option<DtbMemRegion>,
    pub reboot_requested: bool,
    pub kexec_ready: Option<(u64, usize)>,
    pub guest_blob_ready: Option<(u64, usize)>,
}

fn sids(mask: u32) -> impl Iterator<Item = u8> {
    (0..32).filter(move |s| (mask >> s) & 1 != 0)
}

fn flush_sid(r: MmioWin, sid: u8) -> Result<(), &'static str> {
    r.wait_ms(dart::TLB_CMD, dart::TLB_BUSY, 0, 50, "DART TLB timeout")?;
    r.write(dart::TLB_CMD, dart::flush_sid(sid))?;
    r.wait_ms(dart::TLB_CMD, dart::TLB_BUSY, 0, 50, "DART TLB timeout").map(|_| ())
}

fn disable_sid(r: MmioWin, sid: u8) -> Result<(), &'static str> {
    let _ = r.write(dart::DISABLE_STREAMS, 1 << sid);
    let _ = r.write(dart::tcr(sid), 0);
    let _ = r.write(dart::ttbr(sid), 0);
    flush_sid(r, sid)
}

fn dart_width(r: MmioWin, max_sid: u8) -> Result<(u8, u8), &'static str> {
    let (pa, va) = dart::address_widths(r.read(dart::PARAMS3)?);
    if !(36..=48).contains(&pa)
        || !(32..=47).contains(&va)
        || ((r.read(dart::PARAMS1)? >> 24) & 15) != 14
        || (r.read(dart::PROTECT)? & 1) != 0
        || u32::from(max_sid) >= (r.read(dart::PARAMS4)? & 0x1ff)
    {
        return Err("unsupported or locked DART");
    }
    Ok((pa, va))
}

fn warm_reset_dwc3(r: MmioWin) -> Result<(), &'static str> {
    let set_gctl = || {
        let g = r.read(usb::GCTL)?;
        r.write(usb::GCTL, (g & !(GCTL_CORESOFTRESET | usb::GCTL_PRTCAPDIR)) | usb::GCTL_DEVICE | GCTL_DSBLCLKGTNG)
    };
    let wake_phy = || {
        r.update(GUSB2PHYCFG0, GUSB2PHYCFG_SUSPHY | GUSB2PHYCFG_ENBLSLPM | PHYSOFTRST, 0)?;
        r.update(GUSB3PIPECTL0, GUSB3PIPECTL_SUSPENDENABLE | PHYSOFTRST, 0)
    };
    if r.read(usb::DCTL)? & usb::DCTL_RUN_STOP != 0 {
        r.update(usb::DCTL, usb::DCTL_RUN_STOP, 0)?;
        r.wait_ms(usb::DSTS, DSTS_HALTED, DSTS_HALTED, 500, "DWC3 halt timeout")?;
    }
    set_gctl()?;
    wake_phy()?;
    delay_us(100);
    r.update(usb::DCTL, usb::DCTL_CSFTRST, usb::DCTL_CSFTRST)?;
    r.wait_ms(usb::DCTL, usb::DCTL_CSFTRST, 0, 500, "DWC3 CSFTRST timeout")?;
    delay_us(1000);
    set_gctl()?;
    wake_phy()?;
    delay_us(100);
    Ok(())
}

impl HvUsb {
    pub fn start(cfg: UsbHwConfig) -> Result<Self, &'static str> {
        let sid_mask = if cfg.sid_mask == 0 { 1 } else { cfg.sid_mask };
        let max_sid = (31 - sid_mask.leading_zeros()) as u8;
        let regs = MmioWin { base: cfg.dwc3.base, size: cfg.dwc3.size.max(0x10000) };
        if !usb::known_core(regs.read(usb::GSNPSID)?) {
            return Err("DWC3 unpowered or unknown");
        }
        let dart_llt = MmioWin { base: cfg.dart_llt.base, size: cfg.dart_llt.size.max(0x4000) };
        let dart_blk = cfg.dart_blk.map(|b| MmioWin { base: b.base, size: b.size.max(0x4000) });
        let (_, llt_va) = dart_width(dart_llt, max_sid)?;
        let blk = dart_blk.map(|b| dart_width(b, max_sid).map(|(_, va)| (b, va))).transpose()?;
        let eff_va = blk.map_or(llt_va, |(_, va)| va.min(llt_va));
        let iova_base = if cfg.iova_base != 0 { cfg.iova_base } else { T8132_USB_VM_BASE };

        let tables_pa = USB_TABLES.0.get() as u64;
        let slab_pa = USB_SLAB.0.get() as u64;
        // SAFETY: dedicated 16 KiB-aligned static DMA storage in BSS; EL2 identity mapped (VA == PA).
        unsafe {
            let t = &mut *USB_TABLES.0.get();
            t.map_dma_slab_at(tables_pa, slab_pa, iova_base, eff_va).map_err(|_| "USB DART map failed")?;
            (*USB_SLAB.0.get()).0.fill(0);
        }
        entry::clean_dcache(tables_pa, core::mem::size_of::<DartTables>());
        entry::clean_dcache(slab_pa, DMA_SLAB_BYTES);

        warm_reset_dwc3(regs)?;

        for (r, va_bits) in [Some((dart_llt, llt_va)), blk].into_iter().flatten() {
            for sid in sids(sid_mask) {
                disable_sid(r, sid)?;
            }
            let err = r.read(dart::ERROR)?;
            if err != 0 {
                r.write(dart::ERROR, err)?;
            }
            r.write(dart::ERROR_MASK, 0)?;
            let root = dart::ttbr_for_va_bits(tables_pa, va_bits).map_err(|_| "bad DART root")?;
            let mode = dart::tcr_for_va_bits(va_bits).map_err(|_| "bad DART mode")?;
            for sid in sids(sid_mask) {
                r.write(dart::ttbr(sid), root)?;
                r.write(dart::tcr(sid), mode)?;
                flush_sid(r, sid)?;
            }
            r.write(dart::ENABLE_STREAMS, sid_mask)?;
            for sid in sids(sid_mask) {
                flush_sid(r, sid)?;
            }
        }

        // Report EL=2, MMU=on (bit 2), Apple-HV flag (bit 6), hotload_ready=true, ap_wdt flag.
        let mut cap = (u32::from(cfg.chip_id) << 16) | PING_CAP_APPLE_HV | PING_CAP_REPORTED | (1 << 2) | 2;
        if cfg.kexec_staging.is_some() {
            cap |= PING_CAP_HOTLOAD_OK;
        }
        if cfg.ap_wdt_ok {
            cap |= PING_CAP_AP_WDT_OK;
        }

        let mut dev = Self {
            regs,
            dart_llt,
            dart_blk,
            sid_mask,
            iova_base,
            tables_pa,
            slab_pa,
            active: [None; EP_COUNT],
            enabled: 0,
            ep0: Ep0::new(0x1209, 0x0001),
            parser: OtaStreamParser::new(u32::MAX as usize),
            discard: 0,
            rejection: OtaStatus::UnsupportedKind,
            seq: 0,
            rx: (0, 0),
            rx_target: RxTarget::None,
            tx: Tx::Idle,
            pending_reply: None,
            log_pos: 0,
            event: 0,
            epoch: entry::cntpct() as u32,
            capability: cap,
            kexec_staging: cfg.kexec_staging,
            guest_blob_staging: cfg.guest_blob_staging,
            reboot_requested: false,
            kexec_ready: None,
            guest_blob_ready: None,
        };
        dev.start_events()?;
        Ok(dev)
    }

    pub fn dma_regions(&self) -> [DtbMemRegion; 2] {
        [
            DtbMemRegion { base: self.tables_pa, size: core::mem::size_of::<DartTables>() as u64 },
            DtbMemRegion { base: self.slab_pa, size: DMA_SLAB_BYTES as u64 },
        ]
    }

    fn iova(&self, off: usize) -> u64 {
        self.iova_base + off as u64
    }
    fn ptr(&self, off: usize) -> *mut u8 {
        (self.slab_pa as usize + off) as *mut u8
    }

    fn start_events(&mut self) -> Result<(), &'static str> {
        let ev = self.iova(0);
        self.regs.write(usb::GEVNTADRLO, ev as u32)?;
        self.regs.write(usb::GEVNTADRHI, (ev >> 32) as u32)?;
        self.regs.write(usb::GEVNTSIZ, EVENT_BYTES as u32 | (1 << 31))?;
        let count = self.regs.read(usb::GEVNTCOUNT)? & 0xfffc;
        if count != 0 {
            self.regs.write(usb::GEVNTCOUNT, count)?;
        }
        self.regs.update(usb::DCFG, 7 | (0x7f << 3), usb::DCFG_HS)?;
        self.regs.write(usb::DEVTEN, 0x1f)?;
        let mut ep0 = core::mem::replace(&mut self.ep0, Ep0::new(0, 0));
        let mut ok = Ok(());
        ep0.start(|op| {
            if ok.is_ok() {
                ok = self.op(op);
            }
        });
        self.ep0 = ep0;
        ok?;
        self.regs.update(usb::DCTL, usb::DCTL_RUN_STOP, usb::DCTL_RUN_STOP)?;
        self.regs.wait_ms(usb::DSTS, DSTS_HALTED, 0, 500, "DWC3 run timeout").map(|_| ())
    }

    pub fn quiesce(&mut self) {
        let _ = self.regs.write(usb::DEVTEN, 0);
        let _ = self.cancel(0);
        let _ = self.regs.update(usb::DCTL, usb::DCTL_RUN_STOP, 0);
        let _ = self.regs.wait_ms(usb::DSTS, DSTS_HALTED, DSTS_HALTED, 500, "halt");
        for r in [Some(self.dart_llt), self.dart_blk].into_iter().flatten() {
            for sid in sids(self.sid_mask) {
                let _ = disable_sid(r, sid);
            }
        }
    }

    fn command(&self, c: DepCommand) -> Result<u32, &'static str> {
        let [p2, p1, p0, cmd] = usb::depcmd_regs(c.ep);
        let busy = 1 << 10;
        self.regs.wait_ms(cmd, busy, 0, 50, "ep busy")?;
        self.regs.write(p2, c.par2)?;
        self.regs.write(p1, c.par1)?;
        self.regs.write(p0, c.par0)?;
        self.regs.write(cmd, c.cmd)?;
        let res = self.regs.wait_ms(cmd, busy, 0, 50, "ep timeout")?;
        let status = (res >> 12) & 15;
        if status != 0 && !(c.cmd & 15 == 8 && status == 1) {
            return Err("ep command rejected");
        }
        Ok(res)
    }

    fn transfer(&mut self, ep: u8, kind: TrbKind, n: usize, bytes: Option<&[u8]>) -> Result<(), &'static str> {
        let i = usize::from(ep);
        if i >= EP_COUNT || n > CAPACITY[i] || self.active[i].is_some() {
            return Err("invalid/busy transfer");
        }
        if let Some(data) = bytes {
            if data.len() != n {
                return Err("len mismatch");
            }
            // SAFETY: within USB_SLAB bounds.
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr(BUF_OFF[i]), n) };
        }
        entry::clean_invalidate_dcache(self.slab_pa + BUF_OFF[i] as u64, n);
        let trb = Trb::transfer(self.iova(BUF_OFF[i]), n as u32, kind).ok_or("bad TRB")?;
        let pos = TRB_OFF + i * TRB_STRIDE;
        // SAFETY: within USB_SLAB TRB slot.
        unsafe { core::ptr::copy_nonoverlapping(trb.encode().as_ptr(), self.ptr(pos), 16) };
        entry::clean_invalidate_dcache(self.slab_pa + pos as u64, 16);
        let cmd = self.command(DepCommand::start_transfer(ep, self.iova(pos)))?;
        self.active[i] = Some(Transfer { length: n, resource: ((cmd >> 16) & 0x7f) as u8 });
        Ok(())
    }

    fn cancel(&mut self, first: usize) -> Result<(), &'static str> {
        let mut cancelled = false;
        for ep in first..EP_COUNT {
            if let Some(t) = self.active[ep] {
                if let Some(cmd) = DepCommand::end_transfer(ep as u8, t.resource) {
                    if self.command(cmd).is_ok() {
                        self.active[ep] = None;
                        cancelled = true;
                    }
                }
            }
        }
        if cancelled {
            delay_us(100);
        }
        Ok(())
    }

    fn op(&mut self, op: GadgetOp) -> Result<(), &'static str> {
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

    fn complete(&mut self, ep: usize) -> Result<Option<(usize, u8)>, &'static str> {
        let Some(t) = self.active.get(ep).copied().flatten() else { return Ok(None) };
        let pos = TRB_OFF + ep * TRB_STRIDE;
        entry::invalidate_dcache(self.slab_pa + pos as u64, 16);
        // SAFETY: completed TRB inside USB_SLAB.
        let trb = Trb::decode(unsafe { core::slice::from_raw_parts(self.ptr(pos), 16) }).ok_or("bad TRB")?;
        if trb.control & 1 != 0 {
            return Ok(None);
        }
        let actual = t.length.checked_sub(trb.residual() as usize).ok_or("bad residual")?;
        self.active[ep] = None;
        if ep & 1 == 0 {
            entry::invalidate_dcache(self.slab_pa + BUF_OFF[ep] as u64, actual);
        }
        Ok(Some((actual, trb.status())))
    }

    fn mps(&self) -> usize {
        if self.ep0.speed == Usb2Speed::High { 512 } else { 64 }
    }
    pub fn configured(&self) -> bool {
        self.ep0.configuration == 1
    }
    fn terminal_open(&self) -> bool {
        self.configured() && (self.ep0.control_lines & 1 != 0)
    }

    fn handle_event(&mut self, event: Dwc3Event) -> Result<(), &'static str> {
        let mut received = [0u8; 64];
        let (mut length, mut status) = (0, 0);
        if let Dwc3Event::Complete { ep, status: flags, .. } = event {
            let Some((n, s)) = self.complete(ep as usize)? else { return Ok(()) };
            if ep >= 2 && (s != 0 || flags & 1 != 0) {
                return Err("USB bulk error");
            }
            match ep {
                0 => {
                    length = n.min(received.len());
                    // SAFETY: within EP0 OUT buffer.
                    unsafe { core::ptr::copy_nonoverlapping(self.ptr(BUF_OFF[0]), received.as_mut_ptr(), length) };
                }
                1 => {}
                2 => {
                    self.rx = (0, n);
                    return Ok(());
                }
                3 => {
                    match core::mem::replace(&mut self.tx, Tx::Idle) {
                        Tx::Ack(After::Reboot) => self.reboot_requested = true,
                        Tx::Ack(After::Kexec { pa, len }) => self.kexec_ready = Some((pa, len)),
                        Tx::Ack(After::GuestBlob { pa, len }) => self.guest_blob_ready = Some((pa, len)),
                        Tx::Ack(After::RpcReply(total)) if total != 0 => {
                            self.send_rpc_chunk(0, total)?;
                        }
                        Tx::RpcBody { sent, total } if sent < total => {
                            self.send_rpc_chunk(sent, total)?;
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                _ => return Ok(()),
            }
            status = s;
        }
        if event == Dwc3Event::ConnectDone {
            self.ep0.speed = Usb2Speed::from_dsts(self.regs.read(usb::DSTS)?).ok_or("bad speed")?;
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
        if !reset && dtr != 0 && self.ep0.control_lines & 1 == 0 {
            self.cancel(2)?;
            reset = true;
        }
        if reset {
            self.rx_target = RxTarget::None;
            self.parser.reset();
            self.pending_reply = None;
            (self.discard, self.rx, self.tx) = (0, (0, 0), Tx::Idle);
        }
        Ok(())
    }

    fn send_rpc_chunk(&mut self, sent: usize, total: usize) -> Result<(), &'static str> {
        let n = (total - sent).min(CAPACITY[3]);
        // SAFETY: RPC_TX_BUF exclusively owned by boot CPU EL2 loop.
        let slice = unsafe { &(&*RPC_TX_BUF.0.get())[sent..sent + n] };
        self.transfer(3, TrbKind::Normal, n, Some(slice))?;
        self.tx = Tx::RpcBody { sent: sent + n, total };
        Ok(())
    }

    fn send_ack(&mut self, ack: OtaAck, after: After) -> Result<(), &'static str> {
        let bytes = ack.to_bytes();
        self.transfer(3, TrbKind::Normal, bytes.len(), Some(&bytes))?;
        self.tx = Tx::Ack(after);
        Ok(())
    }

    fn accept_header(&mut self, h: OtaHeader) -> core::result::Result<(), OtaStatus> {
        if h.flags & !OTA_FLAG_EXPECT_ACK != 0 {
            return Err(OtaStatus::BadPayload);
        }
        let len = h.payload_len as usize;
        match h.push_kind() {
            Some(PushKind::ProbeRpc) => {
                if len == 0 || len > HV_MAX_PAYLOAD + 64 {
                    return Err(OtaStatus::PayloadTooLarge);
                }
                self.rx_target = RxTarget::Rpc(len);
                Ok(())
            }
            Some(PushKind::KernelKexec) => {
                let Some(stage) = self.kexec_staging else { return Err(OtaStatus::UnsupportedKind) };
                if !(64..=KEXEC_MAX_BYTES).contains(&len) || (len as u64) > stage.size {
                    return Err(OtaStatus::PayloadTooLarge);
                }
                self.rx_target = RxTarget::Kexec { pa: stage.base, len };
                Ok(())
            }
            Some(PushKind::GuestBlob) => {
                let Some(stage) = self.guest_blob_staging else { return Err(OtaStatus::UnsupportedKind) };
                if len < 64 || (len as u64) > stage.size {
                    return Err(OtaStatus::PayloadTooLarge);
                }
                self.rx_target = RxTarget::GuestBlob { pa: stage.base, len };
                Ok(())
            }
            _ => Err(OtaStatus::UnsupportedKind),
        }
    }

    fn receive(
        &mut self,
        bytes: &[u8],
        dispatch_rpc: &mut impl FnMut(&[u8], &mut [u8]) -> usize,
    ) -> (usize, Option<(OtaAck, After)>) {
        let mut used = 0usize;
        while used < bytes.len() {
            let step = if self.discard != 0 {
                let n = self.discard.min(bytes.len() - used);
                used += n;
                self.discard -= n;
                if self.discard != 0 {
                    continue;
                }
                ParseStep::Error(self.rejection)
            } else {
                match self.rx_target {
                    RxTarget::Rpc(len) => {
                        let n = self.parser.payload_remaining().min(bytes.len() - used);
                        // SAFETY: RPC_RX_BUF exclusively accessed by boot CPU.
                        let dst = unsafe { &mut (&mut *RPC_RX_BUF.0.get())[..len] };
                        let s = self.parser.push_payload_chunk(&bytes[used..used + n], dst);
                        used += n;
                        s
                    }
                    RxTarget::Kexec { pa, len } | RxTarget::GuestBlob { pa, len } => {
                        let n = self.parser.payload_remaining().min(bytes.len() - used);
                        // SAFETY: dedicated staging region in DRAM validated at boot.
                        let dst = unsafe { core::slice::from_raw_parts_mut(pa as *mut u8, len) };
                        let s = self.parser.push_payload_chunk(&bytes[used..used + n], dst);
                        used += n;
                        s
                    }
                    RxTarget::None => {
                        used += 1;
                        self.parser.push_header_byte(bytes[used - 1])
                    }
                }
            };
            let (status, detail, after) = match step {
                ParseStep::NeedMore => continue,
                ParseStep::HeaderReady(h) => {
                    self.seq = h.seq;
                    if let Err(e) = self.accept_header(h) {
                        self.rejection = e;
                        self.discard = h.payload_len as usize;
                        self.parser.reset();
                    }
                    continue;
                }
                ParseStep::Error(e) => {
                    self.rx_target = RxTarget::None;
                    (e, 0, After::Idle)
                }
                ParseStep::FrameComplete(h) => {
                    self.seq = h.seq;
                    let target = core::mem::replace(&mut self.rx_target, RxTarget::None);
                    match (h.push_kind(), target) {
                        (Some(PushKind::Ping), _) => (OtaStatus::Ok, self.capability, After::Idle),
                        (Some(PushKind::Reboot), _) => (OtaStatus::Ok, 0, After::Reboot),
                        (Some(PushKind::KernelKexec), RxTarget::Kexec { pa, len }) => {
                            (OtaStatus::Ok, 0, After::Kexec { pa, len })
                        }
                        (Some(PushKind::GuestBlob), RxTarget::GuestBlob { pa, len }) => {
                            (OtaStatus::Ok, len as u32, After::GuestBlob { pa, len })
                        }
                        (Some(PushKind::ProbeRpc), RxTarget::Rpc(len)) => {
                            // SAFETY: RPC_RX_BUF and RPC_TX_BUF are disjoint static buffers owned by boot CPU.
                            let req = unsafe { &(&*RPC_RX_BUF.0.get())[..len] };
                            let tx = unsafe { &mut *RPC_TX_BUF.0.get() };
                            let rlen = dispatch_rpc(req, tx);
                            (OtaStatus::Ok, rlen as u32, After::RpcReply(rlen))
                        }
                        _ => (OtaStatus::UnsupportedKind, 0, After::Idle),
                    }
                }
            };
            return (used, Some((OtaAck::new(status, self.seq, self.epoch, detail), after)));
        }
        (used, None)
    }

    pub fn poll(&mut self, dispatch_rpc: &mut impl FnMut(&[u8], &mut [u8]) -> usize) -> Result<(), &'static str> {
        for _ in 0..EVENT_BYTES / 4 {
            if self.reboot_requested || self.kexec_ready.is_some() {
                break;
            }
            let count = self.regs.read(usb::GEVNTCOUNT)? & 0xffff;
            if count as usize > EVENT_BYTES || count % 4 != 0 {
                return Err("USB event overflow");
            }
            if count == 0 {
                break;
            }
            let pos = self.event;
            entry::invalidate_dcache(self.slab_pa + pos as u64, 4);
            // SAFETY: event ring inside USB_SLAB.
            let word = unsafe { core::ptr::read_volatile(self.ptr(pos).cast::<u32>()) };
            self.event = (pos + 4) % EVENT_BYTES;
            self.regs.write(usb::GEVNTCOUNT, 4)?;
            self.handle_event(Dwc3Event::decode(u32::from_le(word)))?;
        }
        if self.reboot_requested || self.kexec_ready.is_some() || !self.configured() || self.enabled & 0x0c != 0x0c {
            return Ok(());
        }
        if matches!(self.tx, Tx::Idle) {
            if let Some((ack, after)) = self.pending_reply.take() {
                return self.send_ack(ack, after);
            }
        }
        let rx_paused = self.pending_reply.is_some() || !matches!(self.tx, Tx::Idle | Tx::Log);
        if !rx_paused {
            if self.rx.0 < self.rx.1 {
                // SAFETY: completed bulk OUT buffer inside USB_SLAB.
                let bytes = unsafe {
                    core::slice::from_raw_parts(self.ptr(BUF_OFF[2] + self.rx.0), self.rx.1 - self.rx.0)
                };
                let (used, reply) = self.receive(bytes, dispatch_rpc);
                self.rx.0 += used;
                if let Some((ack, after)) = reply {
                    if matches!(self.tx, Tx::Idle) {
                        return self.send_ack(ack, after);
                    }
                    self.pending_reply = Some((ack, after));
                }
            }
            if self.rx.0 == self.rx.1 && self.active[2].is_none() && self.pending_reply.is_none() {
                let mps = self.mps();
                let rem = if !matches!(self.rx_target, RxTarget::None) {
                    self.parser.payload_remaining()
                } else {
                    self.discard
                };
                let arm = rem.clamp(mps, CAPACITY[2]).next_multiple_of(mps);
                self.transfer(2, TrbKind::Normal, arm, None)?;
            }
        }
        if matches!(self.tx, Tx::Idle)
            && self.pending_reply.is_none()
            && self.discard == 0
            && matches!(self.rx_target, RxTarget::None)
            && self.terminal_open()
        {
            let mut chunk = [0u8; 2047];
            let (n, next) = log_copy(self.log_pos, &mut chunk, self.mps());
            if n != 0 {
                self.transfer(3, TrbKind::Normal, n, Some(&chunk[..n]))?;
                self.log_pos = next;
                self.tx = Tx::Log;
            }
        }
        Ok(())
    }
}
