//! Live HDMI scanout on the connector's display pipe (t8132): the `dptx-phy`, the AFKEPV2 port
//! services, the DCPLink IOMFB link, one framebuffer shown through `A408` and `D590`, and the
//! teardown that hands every DMA buffer back before kexec.
//!
//! Wire formats and ordering: docs/hw-specs/apple-m4-t8132.md §5.3 (PHY), §6 (AFKEPV2 and
//! `'ipcx'`), §7 (DCPLink), §8 (IOMFB calls, callbacks and the `D590` ownership rule) and §10
//! (crossbar source select, PHY save/restore, the `ep=0x2a` port route).
//!
//! Cost: one bring-up per boot, bounded by the timeouts below (a few seconds). Afterwards
//! [`Live::poll`] services the DCP when its mailbox receive interrupt fires. It polls once per
//! millisecond only while a phase runs on timers, and while messages arrive that the interrupt
//! has not proven to announce. Otherwise it checks for a missed wake every [`IRQ_SWAP_GUARD_NS`]
//! while a swap is in flight, else at the pace of [`IrqTrust::interval`]. Without a monitor
//! nothing is due, and the mailbox is as quiet as the DCP. `apple-svc` sleeps
//! until that deadline.
use super::*;
use alloc::{borrow::Cow, collections::VecDeque, format};
use apple_hid_display::dcplink::{self, DcpLink, LinkError, LinkPort};
use apple_hid_display::dptx::{ApPortCommand, PhyAction, PortAttributes, PortEvent, PortModel, PortReply, PortResponder, PORT_TYPE_HDMI};
use apple_hid_display::dptx_phy::{self, Block, PhyBus, PhySnapshot};
use apple_hid_display::epic::{self, Packet};
use apple_hid_display::iomfb::{self, calls, sel, IomfbState, PresentWatch, RelayBuffer, SurfaceContents, SwapEvent, SwapLayout, SwapRec, SwapTracker, SwapWait};
use makepad_os_core::boot_splash;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};
use super::super::apple_jit::{self, house_policy::{IrqTrust, Verdict, DOUBT_LIMIT, GUARD_NS}};
use crate::arch::arm64::apple_aic::media::{self, Engine};
use makepad_os_core::abi::{FramebufferInfo, PixelFormat};
use makepad_os_core::safe_hw::{poll_bounded, PollError};
use makepad_os_apple_core::apple_handoff::{
    AppleAppliedMode, AppleDisplayCatalog, AppleDisplayModeEntry, APPLE_DISPLAY_HAS_EDID, APPLE_DISPLAY_NO_MODE,
    APPLE_MODE_PREFERRED, APPLE_SET_MODE_DONE, APPLE_SET_MODE_ERR_BUSY, APPLE_SET_MODE_ERR_NO_MEMORY,
    APPLE_SET_MODE_ERR_NO_SIGNAL, APPLE_SET_MODE_ERR_REFUSED, APPLE_SET_MODE_ERR_ROLLBACK_FAILED,
    APPLE_SET_MODE_ERR_UNAVAILABLE, APPLE_SET_MODE_ERR_UNKNOWN_MODE, APPLE_SET_MODE_PENDING,
};

/// The pipe driven by the HDMI session: `dcpext0` (`apple,ufp = 1`, services `dispext0:`), the
/// primary HDMI pipe (§10.1).
pub(super) const HDMI_UFP: usize = 1;
/// The `dptx-phy` source select that routes `dcpext0` to the PHY and its AUX pins: the pipe's
/// `dp-switch-ufp-endpoint` (§10.1). With `0` the AUX channel stays disconnected.
const HDMI_SOURCE: u8 = 1;
/// AFK endpoints the port bring-up starts (§5.2). `0x20`, `0x22`, `0x23`, `0x25`, `0x2c` and
/// `0x2d` stay closed, which also keeps the firmware's AFK allocations per boot low (§5.1).
const PORT_ENDPOINTS: [u8; 7] = [0x24, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x2b];
const EP_AV_CONTROLLER: u8 = 0x24;
const EP_SAC: u8 = 0x26;
const EP_HDCP: u8 = 0x2b;
/// AP->DCP service commands (§6.3): controller power (`u64 @ +0x10`), SAC boot complete, and
/// the HDCP fuse mask (`u64 @ +0x10`, `0` keeps HDCP off).
const AV_SET_POWER: u32 = 6;
const SAC_BOOT_COMPLETE: u32 = 7;
const HDCP_FUSE_MASK: u32 = 6;
const HDCP_FLAGS: u16 = 4;
const LANES: u8 = 4;
const MS: u64 = 1_000_000;
const LINK_TIMEOUT_NS: u64 = 2_000 * MS;
/// The longest a DCPLink word waits for mailbox room when its call set no tighter deadline.
const POST_WAIT_NS: u64 = 50 * MS;
/// Framebuffer bytes copied into DMA memory per scanout tick.
const FRAME_COPY_BYTES: usize = 4 << 20;
/// DCP syslog ring entries (owned-board telemetry): file and line at `+0x8`, text at `+0x20`.
const SYSLOG_ENTRY: usize = 0xa0;
const FIRMWARE_LOG_LINES: u32 = 400;
const PORT_LOG_LINES: u32 = 200;
const SURFACE_ID: u32 = 1;
/// 32 MiB-aligned `dart-disp` IOVAs spaced 64 MiB apart so 4K BGRA8 (`31.64 MiB`) surfaces never
/// straddle L2 boundaries or collide with `D451` relay buffers.
const SWAPCHAIN_DISP_IOVAS: [u64; 2] = [0x100_0200_0000, 0x100_0600_0000];
const SWAPCHAIN_SURFACE_IDS: [u32; 2] = [1, 2];
/// A second pair for a swapchain of another frame size, which a mode change maps while the
/// live one stays ready for its undo.
const SPARE_SWAPCHAIN_DISP_IOVAS: [u64; 2] = [0x100_0a00_0000, 0x100_0e00_0000];
const SPARE_SURFACE_IDS: [u32; 2] = [3, 4];
const EXTRA_SURFACE_IDS: [u32; 2] = [5, 6];
/// The live swapchain's buffers past its first two, apart from both pairs.
const EXTRA_SCANOUT_IOVAS: [u64; 2] = [0x100_1200_0000, 0x100_1600_0000];
const D451_RELAY_BASE: u64 = 0x100_2000_0000;
const D451_MAX_RELAY_BYTES: usize = 64 << 20;
const D451_RELAY_STRIDE: u64 = 0x400_0000;
/// Every `dart-disp` address a swapchain buffer can take, with the surface id used there.
const DISP_SLOTS: [(u64, u32); 6] = [
    (SWAPCHAIN_DISP_IOVAS[0], SWAPCHAIN_SURFACE_IDS[0]),
    (SWAPCHAIN_DISP_IOVAS[1], SWAPCHAIN_SURFACE_IDS[1]),
    (SPARE_SWAPCHAIN_DISP_IOVAS[0], SPARE_SURFACE_IDS[0]),
    (SPARE_SWAPCHAIN_DISP_IOVAS[1], SPARE_SURFACE_IDS[1]),
    (EXTRA_SCANOUT_IOVAS[0], EXTRA_SURFACE_IDS[0]),
    (EXTRA_SCANOUT_IOVAS[1], EXTRA_SURFACE_IDS[1]),
];
/// The address space between two of them: the largest frame a swapchain buffer holds.
const DISP_SLOT_BYTES: u64 = SWAPCHAIN_DISP_IOVAS[1] - SWAPCHAIN_DISP_IOVAS[0];
/// The boot swapchain has at most this many buffers; their ids are their slots.
pub const BOOT_SWAPCHAIN_BUFFERS: u32 = 4;
/// The link settles this long after a runtime `A413`, as after the boot mode set.
const MODE_SETTLE_NS: u64 = 300 * MS;
/// Bounds the drain before a runtime mode change and each wait for a `D590` in it.
const MODE_FRAME_NS: u64 = 1_500 * MS;
/// Once the mailbox receive interrupt has proven itself, a pass still runs this often while a
/// swap is in flight, so a lost wake delays a `D590` by one 60 Hz frame at most.
const IRQ_SWAP_GUARD_NS: u64 = 16 * MS;
/// A swap without its `D590` this long, while a newer frame waits, is given up.
const SWAP_OVERDUE_NS: u64 = 2_000 * MS;
/// Quiets repetitive per-frame `D006`/`D590` logs once steady-state swapchain flipping is active.
static DCP_QUIET: AtomicBool = AtomicBool::new(false);
/// The receive-not-empty line among an ASC's mailbox interrupts. Its four lines are
/// consecutive and by number send-empty, send-not-empty, receive-empty, receive-not-empty
/// (`docs/hw-specs/apple-m4-agx-g16g.md` §1.1); the device tree may list them in another order.
fn mailbox_rx_line(lines: &[u32]) -> Option<u32> {
    let mut block: [u32; 4] = lines.get(..4)?.try_into().ok()?;
    block.sort_unstable();
    block.windows(2).all(|w| w[0].checked_add(1) == Some(w[1])).then_some(block[3])
}

/// The `interrupts` of the Apple device tree node whose first register window is the ASC at
/// `asc_base`, the window stage 1 copied into the pipe's `asc` register.
fn asc_interrupts(asc_base: u64) -> Vec<u32> {
    use super::super::apple_mmu;
    let fdt = apple_mmu::fdt_region();
    // SAFETY: the boot FDT stays mapped read-only at `fdt_va` for the kernel's lifetime.
    let bytes = unsafe { core::slice::from_raw_parts(apple_mmu::fdt_va() as *const u8, fdt.size as usize) };
    let Ok(dtb) = DtbView::parse(bytes) else { return Vec::new() };
    let Some(adt) = super::super::apple_gpu::find_adt(dtb.reserved_regions().as_slice()) else { return Vec::new() };
    let mut lines = Vec::new();
    adt.walk(|n, p| {
        let asc = n.prop("compatible").is_some_and(|c| c.split(|&b| b == 0).any(|s| s == b"iop,ascwrap-v6"));
        if !asc || adt.translate_reg_with_ancestors(n, p, 0).is_none_or(|r| r.base != asc_base) {
            return false;
        }
        lines = n.prop("interrupts").unwrap_or_default().chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        true
    });
    lines
}

/// The DCP mailbox receive interrupt. It advances `apple-svc`'s sleep word, so a message wakes
/// the display owner at once. One-shot: it is armed after each pass that drained the mailbox.
struct RxIrq {
    line: u32,
    /// The line's interrupt count when it was last armed.
    seen: u32,
    /// [`Hub::drains`] when it was last armed.
    drains: u32,
    armed: bool,
    trust: IrqTrust,
}

impl RxIrq {
    fn fired(&self) -> bool { self.armed && media::hits(Engine::Dcp) != self.seen }

    /// Weighs a pass against the line. A wake that finds nothing counts against it only if
    /// nothing drained the mailbox since the arm. True when that wake was useful.
    fn judge(&mut self, woken: bool, pending: bool, drains: u32, now: u64) -> bool {
        let work = pending || (woken && drains != self.drains);
        match self.trust.judge(woken, work, now) {
            Verdict::Same => {}
            Verdict::Live => { let _ = writeln!(LogWriter, "[disp] hdmi: mailbox receive interrupt {:#x} live", self.line); }
            Verdict::Off => {
                self.armed = false;
                let _ = writeln!(LogWriter, "[disp] hdmi: mailbox interrupt {:#x} {} {DOUBT_LIMIT} times in a row; polling",
                    self.line, if pending { "missed a message" } else { "fired with nothing to read" });
            }
        }
        !woken || work
    }
}

fn word(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn word64(b: &[u8], at: usize) -> u64 {
    u64::from(word(b, at)) | u64::from(word(b, at + 4)) << 32
}

fn text(b: &[u8]) -> String {
    let start = b.iter().position(|&c| c >= 0x20).unwrap_or(b.len());
    let b = &b[start..];
    ascii(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())])
}

fn dcp_log(args: fmt::Arguments<'_>) {
    if !DCP_QUIET.load(Ordering::Relaxed) {
        let _ = writeln!(LogWriter, "[disp] dcp {args}");
    }
}

/// `u64 arg @ +0x10` in a zeroed payload of `len` bytes.
fn try_arg_payload(len: usize, arg: u64) -> Option<Vec<u8>> {
    if len < 0x18 { return None; }
    let mut p = Vec::new();
    p.try_reserve_exact(len).ok()?;
    p.resize(len, 0);
    p[0x10..0x18].copy_from_slice(&arg.to_le_bytes());
    Some(p)
}

/// The `dptx-phy` windows: `reg[0]` PLL/common/lanes/AUX, `reg[1]` the wrapper (§5.3).
struct PhyRegs { phy: Regs, wrapper: Regs, faulted: bool }
impl PhyRegs {
    fn map(node: &DtbNode) -> Result<Self> {
        Ok(Self { phy: Window::map(node.reg(0), 0x10000)?.regs, wrapper: Window::map(node.reg(1), 0x4000)?.regs, faulted: false })
    }
    fn block(&self, b: Block) -> Regs { if b == Block::Phy { self.phy } else { self.wrapper } }
    /// Power groups, source, lane 0 and the AUX registers the workaround touches.
    fn snapshot(&mut self) -> [u32; 6] {
        [self.read(Block::Wrapper, dptx_phy::WRAPPER_POWER), self.read(Block::Wrapper, dptx_phy::WRAPPER_SOURCE), self.read(Block::Phy, 0x5000),
            self.read(Block::Phy, dptx_phy::AUX_CONTROL), self.read(Block::Phy, 0xd00c), self.read(Block::Phy, 0xd408)]
    }
}
impl PhyBus for PhyRegs {
    fn read(&mut self, b: Block, off: u32) -> u32 {
        if !self.ok() { return u32::MAX; }
        let v = self.block(b).read(off);
        v.unwrap_or_else(|_| { self.faulted = true; u32::MAX })
    }
    fn write(&mut self, b: Block, off: u32, v: u32) {
        if self.ok() && self.block(b).write(off, v).is_err() { self.faulted = true; }
    }
    fn delay_us(&mut self, us: u32) { TimerClock.wait(u64::from(us) * 1000); }
    fn ok(&self) -> bool { !self.faulted && !apple_hw::serror_pending() }
}

/// One AFK endpoint's mailbox words and shared buffer; the hub moves the words.
struct AfkPort { ep: u8, fw: Rc<RefCell<FwDmaState>>, index: Option<usize>, inbox: VecDeque<u64>, outbox: VecDeque<u64> }
impl AfkPort {
    fn with<R>(&self, f: impl FnOnce(&AppleDmaBuf) -> R) -> Option<R> {
        let i = self.index.filter(|_| !apple_hw::serror_pending())?;
        Some(f(&self.fw.borrow().buffers[i]))
    }
}
impl SharedMem for AfkPort {
    fn read(&self, off: usize, dst: &mut [u8]) { let _ = self.with(|b| b.read(off, dst)); }
    fn write(&mut self, off: usize, src: &[u8]) { let _ = self.with(|b| b.write(off, src)); }
    fn r32(&self, off: usize) -> u32 { self.with(|b| b.r32(off)).unwrap_or(u32::MAX) }
    fn w32(&mut self, off: usize, v: u32) { let _ = self.with(|b| b.w32(off, v)); }
}
impl AfkLink for AfkPort {
    fn send(&mut self, m: u64) -> core::result::Result<(), HalError> {
        self.outbox.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
        self.outbox.push_back(m);
        Ok(())
    }
    fn recv(&mut self) -> Option<u64> { self.inbox.pop_front() }
    fn alloc_shared(&mut self, bytes: usize) -> core::result::Result<u64, HalError> {
        let iova = DartBuffers(self.fw.clone()).alloc_buffer(self.ep, bytes)?;
        self.index = Some(self.fw.borrow().buffers.len() - 1);
        Ok(iova)
    }
    fn release_shared(&mut self) { self.index = None; }
}

struct Service { channel: u16, token: u64, name: String }

struct Svc {
    ep: u8,
    afk: AfkEndpoint<AfkPort>,
    ready: bool,
    init_done: bool,
    broken: bool,
    ool_seen: bool,
    services: Vec<Service>,
    pending_v2: VecDeque<(Vec<u8>, u64)>,
}

/// An AP->DCP command waiting for its response (matched on endpoint, channel, correlation).
struct Pending { ep: u8, channel: u16, correlation: u8, what: &'static str, tracked: bool, reply: Option<(u32, Vec<u8>)> }

/// What the DCP did on the port channels.
#[derive(Default)]
struct PortWatch { activated: Option<u16>, deactivated: u32, not_responding: u32, link_changes: u32, downspread: bool }

/// Owns the coprocessor and moves every endpoint's traffic, so that a DCPLink wait can keep
/// the AFK services answered (§7.2 re-entrancy rule).
struct Hub {
    kit: Kit,
    fw: Rc<RefCell<FwDmaState>>,
    svcs: Vec<Svc>,
    link_words: VecDeque<u64>,
    phy: Option<PhyRegs>,
    hpd: Option<Regs>,
    ports: Vec<(u16, PortResponder)>,
    watch: PortWatch,
    pending: Vec<Pending>,
    correlation: u8,
    /// Last report word per `(endpoint, channel)`, with its repeat count.
    reports: Vec<(u8, u16, u32, u32)>,
    fw_lines: u32,
    port_lines: u32,
    link_started: bool,
    link_active: bool,
    link_closed: bool,
    ool_seen: bool,
    in_retry: bool,
    deadline_ns: Option<u64>,
    fault: Option<Cow<'static, str>>,
    opened_port: Option<u16>,
    opened_av: Option<u16>,
    opened_channels: Vec<(u8, u16)>,
    /// Counts events taken from the inbound mailbox, by any pump.
    drains: u32,
}

impl Hub {
    fn fail(&mut self, what: impl Into<Cow<'static, str>>) {
        if self.fault.is_none() {
            let msg = what.into();
            let _ = writeln!(LogWriter, "[disp] hdmi: {msg}");
            self.fault = Some(msg);
        }
    }

    fn fail_static(&mut self, what: &'static str) {
        self.fail(Cow::Borrowed(what));
    }

    fn deadline_expired(&self) -> bool {
        self.deadline_ns.is_some_and(|d| TimerClock.now_ns().wrapping_sub(d) < (1u64 << 63))
    }

    fn svc_index(&self, ep: u8) -> Option<usize> { self.svcs.iter().position(|s| s.ep == ep) }

    fn hpd_level(&self) -> core::result::Result<Option<bool>, &'static str> {
        match self.hpd {
            Some(r) => r.read(0).map(|v| Some(v & 1 != 0)),
            None => Ok(None),
        }
    }

    /// True once the outbound mailbox has room, waiting at most until `deadline_ns`, so a
    /// `kit.send` or syslog ACK never blocks in the RTKit post wait. Without a deadline it does
    /// not wait: the caller leaves its words queued for the next pump.
    fn wait_can_send_bounded(&mut self) -> bool {
        while !self.kit.mailbox().can_send() {
            if !self.kit.mailbox().mmio().ok() {
                self.fail_static("display bus fault");
                return false;
            }
            if self.deadline_ns.is_none() {
                return false;
            }
            if self.deadline_expired() {
                self.fail_static("hub operation deadline exceeded");
                return false;
            }
            TimerClock.wait(50_000);
        }
        true
    }

    /// Posts queued AFK words while the mailbox has room; false only on a fault.
    fn flush(&mut self) -> bool {
        for i in 0..self.svcs.len() {
            let ep = self.svcs[i].ep;
            while let Some(m) = self.svcs[i].afk.link_mut().outbox.front().copied() {
                if !self.wait_can_send_bounded() {
                    return self.fault.is_none();
                }
                let _ = self.svcs[i].afk.link_mut().outbox.pop_front();
                if let Err(e) = self.kit.send(ep, m) {
                    self.svcs[i].afk.link_mut().outbox.clear();
                    self.svcs[i].broken = true;
                    self.fail(format!("ep={ep:#x} mailbox send {e:?}"));
                    return false;
                }
            }
        }
        self.fault.is_none()
    }

    fn flush_pending_v2(&mut self, i: usize) -> bool {
        let ep = self.svcs[i].ep;
        loop {
            if self.fault.is_some() || self.svcs[i].broken {
                return false;
            }
            if self.deadline_expired() {
                self.fail_static("hub operation deadline exceeded");
                return false;
            }
            let send_res = {
                let svc = &mut self.svcs[i];
                let Some((pkt, queued_at)) = svc.pending_v2.front_mut() else {
                    if svc.ool_seen {
                        svc.broken = true;
                        self.fail(format!("ep={ep:#x} unsupported out-of-line packet"));
                        return false;
                    }
                    return true;
                };
                let queued_at = *queued_at;
                (svc.afk.send_v2_slice(pkt), queued_at)
            };
            match send_res {
                (Ok(()), _) => {
                    let _ = self.svcs[i].pending_v2.pop_front();
                    if !self.flush() {
                        return false;
                    }
                }
                (Err(dcp::AfkError::RingFull), queued_at) => {
                    if TimerClock.now_ns().wrapping_sub(queued_at) >= 500 * MS {
                        self.svcs[i].broken = true;
                        self.fail(format!("ep={ep:#x} AFK TX ring backpressure timeout"));
                        return false;
                    }
                    return true;
                }
                (Err(e), _) => {
                    self.svcs[i].broken = true;
                    self.fail(format!("ep={ep:#x} pending AFK send {e:?}"));
                    return false;
                }
            }
        }
    }

    fn route_app_word(&mut self, ep: u8, m: u64) -> bool {
        if ep == dcp::EP_DCPLINK {
            if self.link_closed {
                self.fail_static("unexpected DCPLink activity after link closed");
                return false;
            }
            if self.link_words.len() >= 4096 || self.link_words.try_reserve(1).is_err() {
                self.fail_static("DCPLink word queue overflow or out of memory");
                return false;
            }
            self.link_words.push_back(m);
        } else if let Some(i) = self.svc_index(ep) {
            if !self.svcs[i].broken {
                if self.svcs[i].afk.link().inbox.len() >= 256 || self.svcs[i].afk.link_mut().inbox.try_reserve(1).is_err() {
                    self.svcs[i].broken = true;
                    self.fail_static("AFK inbox overflow or out of memory");
                    return false;
                }
                self.svcs[i].afk.link_mut().inbox.push_back(m);
            }
        } else {
            let _ = writeln!(LogWriter, "[disp] hdmi: word for unopened ep={ep:#x}: {m:#018x}");
        }
        true
    }

    fn drain_kit_inbox(&mut self) -> (bool, bool) {
        let mut moved = false;
        let mut eps = [0u8; PORT_ENDPOINTS.len() + 1];
        eps[0] = dcp::EP_DCPLINK;
        let count = 1 + self.svcs.len().min(PORT_ENDPOINTS.len());
        for (dst, svc) in eps[1..count].iter_mut().zip(self.svcs.iter()) {
            *dst = svc.ep;
        }
        self.kit.mailbox().mmio().inbox_only.set(true);
        let mut ok = true;
        'outer: for &ep in &eps[..count] {
            loop {
                match self.kit.recv(ep) {
                    Ok(Some(m)) => {
                        moved = true;
                        if !self.route_app_word(ep, m) {
                            ok = false;
                            break 'outer;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        self.fail(format!("RTKit inbox {e:?}"));
                        ok = false;
                        break 'outer;
                    }
                }
            }
        }
        self.kit.mailbox().mmio().inbox_only.set(false);
        (ok, moved)
    }

    /// True while the coprocessor has words in the inbound mailbox.
    fn inbox_pending(&self) -> bool {
        let r = self.kit.mailbox().regs();
        self.kit.mailbox().mmio().r32(r.i2a_control) & mailbox::CONTROL_EMPTY == 0
    }

    /// True while AFK words or packets wait for room to go out; only a later pump sends them.
    fn tx_queued(&self) -> bool {
        self.svcs.iter().any(|s| !s.pending_v2.is_empty() || !s.afk.link().outbox.is_empty())
    }

    /// Drains pre-existing software-queued words and up to 64 waiting RTKit mailbox events into
    /// per-endpoint queues without servicing endpoint packets; returns `(mailbox_empty, any_moved)`.
    fn pump_mailbox(&mut self) -> (bool, bool) {
        let (ok, mut moved) = self.drain_kit_inbox();
        if !ok {
            return (false, moved);
        }
        let mut mbox_empty = false;
        for _ in 0..64 {
            if self.deadline_expired() {
                self.fail(String::from("hub operation deadline exceeded"));
                return (false, moved);
            }
            if !self.kit.mailbox().mmio().ok() {
                self.fail(format!(
                    "display bus fault (display_mmio={} seam={} serror={})",
                    super::display_mmio_faults(),
                    apple_hw::seam_faults(),
                    apple_hw::serror_pending()
                ));
                return (false, moved);
            }
            // An I2A event may need an ACK (SYSLOG_LOG) inside kit.poll(): confirm A2I headroom
            // first so it never blocks in the RTKit post wait; without room, retry next pump.
            if self.inbox_pending() && !self.wait_can_send_bounded() {
                return (false, moved);
            }
            let event = self.kit.poll();
            if matches!(event, Ok(Some(_))) {
                self.drains = self.drains.wrapping_add(1);
            }
            match event {
                Ok(None) => {
                    mbox_empty = true;
                    break;
                }
                Ok(Some(RtkitEvent::App { ep })) => {
                    moved = true;
                    let Ok(Some(m)) = self.kit.recv(ep) else { continue };
                    if !self.route_app_word(ep, m) {
                        return (false, true);
                    }
                }
                Ok(Some(RtkitEvent::Syslog { index })) => {
                    moved = true;
                    self.firmware_log(index);
                }
                Ok(Some(RtkitEvent::Crashed { log_iova })) => {
                    let tx = self.fw.borrow().dart.translate(log_iova);
                    let _ = writeln!(LogWriter, "[disp] hdmi: crash at t_ms={} translate={tx:x?}", TimerClock.now_ns() / MS);
                    self.crash_text(log_iova);
                    self.fail(format!("DCP crashed, log at {log_iova:#x}"));
                    for svc in &mut self.svcs { svc.broken = true; }
                    return (false, true);
                }
                Ok(Some(_)) => {
                    if self.kit.state() != BootState::Running || self.kit.mailbox().mmio().session_fault.get() {
                        self.fail(String::from("RTKit restarted or faulted during session"));
                        for svc in &mut self.svcs { svc.broken = true; }
                        return (false, true);
                    }
                    moved = true;
                }
                Err(e) => {
                    self.fail(format!("RTKit {e:?}"));
                    for svc in &mut self.svcs { svc.broken = true; }
                    return (false, true);
                }
            }
        }
        (mbox_empty, moved)
    }

    /// One round: queued words out, up to 64 mailbox events in, then each endpoint's packets.
    /// Returns `(mailbox_empty, any_moved)`.
    fn pump_step(&mut self) -> (bool, bool) {
        if self.fault.is_some() { return (false, false); }
        if self.deadline_expired() {
            self.fail(String::from("hub operation deadline exceeded"));
            return (false, false);
        }
        if !self.flush() { return (false, false); }
        let (mbox_empty, mut moved) = self.pump_mailbox();
        for i in 0..self.svcs.len() {
            if self.fault.is_some() { break; }
            if self.deadline_expired() {
                self.fail(String::from("hub operation deadline exceeded"));
                break;
            }
            moved |= self.service(i);
        }
        let _ = self.flush();
        (mbox_empty, moved)
    }

    fn pump(&mut self) -> bool { self.pump_step().1 }

    fn service(&mut self, i: usize) -> bool {
        let mut moved = false;
        if !self.flush_pending_v2(i) || self.svcs[i].ool_seen {
            return false;
        }
        for _ in 0..64 {
            if self.fault.is_some() || self.svcs[i].ool_seen { break; }
            if self.deadline_expired() {
                self.fail(String::from("hub operation deadline exceeded"));
                break;
            }
            let svc = &mut self.svcs[i];
            if svc.broken { break; }
            let ep = svc.ep;
            let event = match svc.afk.poll() {
                Ok(None) if svc.ready && svc.afk.shared().is_some() => svc.afk.drain_rx(),
                other => other,
            };
            match event {
                Ok(None) => break,
                Ok(Some(AfkEvent::Ready)) => {
                    svc.ready = true;
                    let ok = self.send_v2_internal(i, epic::CONTROL_AP_READY);
                    let _ = writeln!(LogWriter, "[disp] ep={ep:#x} AFK ready, AP_READY ok={ok}");
                    if !ok {
                        self.svcs[i].broken = true;
                        self.fail_static("AFK CONTROL_AP_READY send failed");
                        break;
                    }
                }
                Ok(Some(AfkEvent::Stopped)) => { let _ = writeln!(LogWriter, "[disp] ep={ep:#x} AFK stopped"); }
                Ok(Some(AfkEvent::Unknown(m))) => { let _ = writeln!(LogWriter, "[disp] ep={ep:#x} AFK unknown word {m:#018x}"); }
                Ok(Some(_)) => {}
                Err(e) => {
                    let _ = writeln!(LogWriter, "[disp] ep={ep:#x} AFK error {e:?}");
                    self.svcs[i].broken = true;
                    while let Some(qe) = self.svcs[i].afk.take_raw() {
                        if self.fault.is_some() { break; }
                        self.packet(i, &qe.payload);
                    }
                    break;
                }
            }
            moved = true;
            while let Some(qe) = self.svcs[i].afk.take_raw() {
                if self.fault.is_some() { break; }
                if self.deadline_expired() {
                    self.fail(String::from("hub operation deadline exceeded"));
                    break;
                }
                self.packet(i, &qe.payload);
            }
        }
        moved
    }

    fn packet(&mut self, i: usize, pkt: &[u8]) {
        let ep = self.svcs[i].ep;
        match epic::parse(pkt) {
            Ok(Packet::Control { op, .. }) => {
                if pkt.get(epic::HEADER + 1..epic::HEADER + 4).is_some_and(|b| b != [0; 3]) {
                    let _ = writeln!(LogWriter, "[disp] ep={ep:#x} control packet {:02x?}", &pkt[..pkt.len().min(16)]);
                }
                if op == epic::CONTROL_AP_READY {
                    if !self.send_v2_internal(i, epic::CONTROL_INIT_DONE) {
                        let _ = writeln!(LogWriter, "[disp] ep={ep:#x} CONTROL_INIT_DONE send failed");
                        self.svcs[i].broken = true;
                        self.fail_static("AFK CONTROL_INIT_DONE send failed");
                    }
                } else if op == epic::CONTROL_INIT_DONE {
                    self.svcs[i].init_done = true;
                }
                let _ = writeln!(LogWriter, "[disp] ep={ep:#x} control op={op}");
            }
            Ok(Packet::Publish { channel, token, name }) => {
                let name = ascii(&name);
                let _ = writeln!(LogWriter, "[disp] ep={ep:#x} service ch={channel} token={token:#x} \"{name}\"");
                let svcs = &mut self.svcs[i].services;
                if let Some(existing) = svcs.iter_mut().find(|s| s.channel == channel && s.name == name) {
                    existing.token = token;
                } else if svcs.len() < 32 {
                    if svcs.try_reserve(1).is_err() {
                        self.svcs[i].broken = true;
                        self.fail_static("AFK service table out of memory");
                        return;
                    }
                    svcs.push(Service { channel, token, name });
                }
            }
            Ok(Packet::Open { channel, .. } | Packet::Close { channel, .. }) => {
                let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={channel} open/close report {:02x?}", &pkt[0x10..pkt.len().min(0x18)]);
            }
            Ok(Packet::Report { channel, cmd, payload, .. }) => self.report(ep, channel, cmd, &payload),
            Ok(Packet::Command { channel, token, correlation, cmd, flags, capacity, payload }) => {
                self.request(i, &epic::Command { channel, token, correlation, cmd, flags, payload: &payload }, capacity);
            }
            Ok(Packet::Response { channel, correlation, status, cmd, payload, .. }) => self.response(ep, channel, correlation, status, cmd, payload),
            Ok(Packet::OutOfLine { channel, token, category, correlation }) => {
                let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={channel} cat={category} corr={correlation} unsupported out-of-line packet");
                self.ool_seen = true;
                self.svcs[i].ool_seen = true;
                if category == epic::CATEGORY_COMMAND {
                    let req = epic::Command { channel, token, correlation, cmd: 0, flags: 0, payload: &[] };
                    if let Some(pkt) = epic::try_encode_response(0, &req, epic::IO_RETURN_UNSUPPORTED, &[]) {
                        let _ = self.send_v2_retry(i, pkt);
                    }
                }
                if self.svcs[i].pending_v2.is_empty() {
                    self.svcs[i].broken = true;
                    self.fail(format!("ep={ep:#x} unsupported out-of-line packet"));
                }
            }
            Ok(other) => { let _ = writeln!(LogWriter, "[disp] ep={ep:#x} packet {other:?}"); }
            Err(e) => {
                if matches!(e, epic::EpicError::TruncatedOutOfLine) {
                    self.ool_seen = true;
                    self.svcs[i].ool_seen = true;
                }
                self.svcs[i].broken = true;
                self.fail(format!("ep={ep:#x} unparsed {e:?}"));
                let _ = writeln!(LogWriter, "[disp] ep={ep:#x} unparsed {e:?} len={} {:02x?}", pkt.len(), &pkt[..pkt.len().min(48)]);
            }
        }
    }

    /// Reports repeat; each change of the status word at `+0x10` is logged once.
    fn report(&mut self, ep: u8, channel: u16, cmd: u32, payload: &[u8]) {
        let w = word(payload, 0x10);
        match self.reports.iter_mut().find(|r| r.0 == ep && r.1 == channel) {
            Some(r) if r.2 == w => r.3 += 1,
            Some(r) => {
                (r.2, r.3) = (w, 1);
                let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={channel} report cmd={cmd} word={w:#x} len={}", payload.len());
            }
            None => {
                if self.reports.try_reserve(1).is_ok() {
                    self.reports.push((ep, channel, w, 1));
                }
                let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={channel} report cmd={cmd} word={w:#x} len={}", payload.len());
            }
        }
    }

    fn port_log(&mut self, args: fmt::Arguments<'_>) {
        if self.port_lines < PORT_LOG_LINES {
            self.port_lines += 1;
            let _ = writeln!(LogWriter, "[disp] port {args}");
        }
    }

    fn pump_on_backpressure(&mut self, skip_svc: usize) {
        let _ = self.pump_mailbox();
        if !self.in_retry {
            self.in_retry = true;
            for j in 0..self.svcs.len() {
                if j != skip_svc && self.fault.is_none() && !self.deadline_expired() {
                    let _ = self.service(j);
                }
            }
            self.in_retry = false;
        }
    }

    fn send_v2_retry(&mut self, i: usize, mut pkt: Vec<u8>) -> core::result::Result<(), dcp::AfkError> {
        if self.fault.is_some() {
            return Err(dcp::AfkError::Link(HalError::Io));
        }
        if self.link_active {
            if self.svcs[i].pending_v2.len() >= 64 || self.svcs[i].pending_v2.try_reserve(1).is_err() {
                self.svcs[i].broken = true;
                self.fail_static("AFK pending TX queue overflow or out of memory");
                return Err(dcp::AfkError::RingFull);
            }
            self.svcs[i].pending_v2.push_back((pkt, TimerClock.now_ns()));
            return if self.flush_pending_v2(i) { Ok(()) } else { Err(dcp::AfkError::RingFull) };
        }
        let start = TimerClock.now_ns();
        loop {
            if self.fault.is_some() {
                return Err(dcp::AfkError::Link(HalError::Io));
            }
            if self.deadline_expired() {
                self.fail(String::from("hub operation deadline exceeded"));
                return Err(dcp::AfkError::RingFull);
            }
            match self.svcs[i].afk.send_v2_slice(&mut pkt) {
                Ok(()) => {
                    return if self.flush() { Ok(()) } else { Err(dcp::AfkError::Link(HalError::Io)) };
                }
                Err(dcp::AfkError::RingFull) => {
                    if !self.flush() {
                        return Err(dcp::AfkError::Link(HalError::Io));
                    }
                    self.pump_on_backpressure(i);
                    if self.fault.is_some() || self.deadline_expired() || TimerClock.now_ns().wrapping_sub(start) >= 500 * MS {
                        if self.deadline_expired() {
                            self.fail(String::from("hub operation deadline exceeded"));
                        }
                        return Err(dcp::AfkError::RingFull);
                    }
                    TimerClock.wait(100_000);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn send_v2_internal(&mut self, i: usize, op: u32) -> bool {
        if self.link_active {
            let Some(pkt) = epic::try_encode_control(0, op) else {
                self.svcs[i].broken = true;
                self.fail_static("AFK control encode OOM");
                return false;
            };
            return self.send_v2_retry(i, pkt).is_ok();
        }
        let start = TimerClock.now_ns();
        loop {
            if self.fault.is_some() {
                return false;
            }
            if self.deadline_expired() {
                self.fail(String::from("hub operation deadline exceeded"));
                return false;
            }
            match self.svcs[i].afk.send_v2_internal(op) {
                Ok(()) => return self.flush(),
                Err(dcp::AfkError::RingFull) => {
                    if !self.flush() {
                        return false;
                    }
                    self.pump_on_backpressure(i);
                    if self.fault.is_some() || self.deadline_expired() || TimerClock.now_ns().wrapping_sub(start) >= 500 * MS {
                        if self.deadline_expired() {
                            self.fail(String::from("hub operation deadline exceeded"));
                        }
                        return false;
                    }
                    TimerClock.wait(100_000);
                }
                Err(_) => return false,
            }
        }
    }

    /// Answers a DCP->AP request; port requests drive the PHY (§6.3).
    fn request(&mut self, i: usize, req: &epic::Command, capacity: u32) {
        let ep = self.svcs[i].ep;
        if (capacity as usize) < epic::IPCX_HEADER {
            let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={} request cmd={} short capacity {capacity:#x} < {:#x}", req.channel, req.cmd, epic::IPCX_HEADER);
            self.svcs[i].broken = true;
            self.fail(format!("ep={ep:#x} short response capacity"));
            return;
        }
        let (status, out, activated) = if ep == dcp::EP_DPTX {
            self.port_request(req, capacity)
        } else {
            let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={} request cmd={} len={:#x}: unsupported", req.channel, req.cmd, req.payload.len());
            (epic::IO_RETURN_UNSUPPORTED, Vec::new(), false)
        };
        let Some(resp) = epic::try_encode_response(0, req, status, &out) else {
            self.svcs[i].broken = true;
            self.fail_static("AFK response encode OOM");
            return;
        };
        if let Err(e) = self.send_v2_retry(i, resp) {
            let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={} response send {e:?}", req.channel);
            self.svcs[i].broken = true;
            self.fail_static("AFK response send failed");
            return;
        }
        if activated {
            // The sink's hot-plug line, then an interrupt request so the DCP samples it.
            match self.hpd_level() {
                Ok(Some(level)) => {
                    self.port_command(req.channel, ApPortCommand::HotPlugDetectChange(level));
                    self.port_command(req.channel, ApPortCommand::InterruptRequest);
                }
                Ok(None) => {}
                Err(e) => {
                    self.svcs[i].broken = true;
                    self.fail(format!("ep={ep:#x} ch={} HPD GPIO read failed: {e:?}", req.channel));
                }
            }
        }
    }

    fn port_request(&mut self, req: &epic::Command, capacity: u32) -> (u32, Vec<u8>, bool) {
        let ch = req.channel;
        let answer = if let Some(at) = self.ports.iter().position(|p| p.0 == ch) {
            self.ports[at].1.answer(req.flags, req.cmd, req.payload)
        } else if self.ports.try_reserve(1).is_err() {
            Err(epic::IO_RETURN_UNSUPPORTED)
        } else {
            self.ports.push((ch, PortResponder::new(PortModel { max_lanes: LANES, ..PortModel::default() })));
            let at = self.ports.len() - 1;
            self.ports[at].1.answer(req.flags, req.cmd, req.payload)
        };
        let max_payload = (capacity as usize).saturating_sub(epic::IPCX_HEADER);
        let bounded_copy = |src: &[u8]| -> Vec<u8> {
            let n = src.len().min(max_payload);
            let mut out = Vec::new();
            if out.try_reserve_exact(n).is_ok() {
                out.extend_from_slice(&src[..n]);
            }
            out
        };
        let a = match answer {
            Ok(a) => a,
            Err(status) => {
                self.port_log(format_args!("ch={ch} group={} cmd={} len={:#x}: rejected, status {status:#x}", req.flags, req.cmd, req.payload.len()));
                return (status, bounded_copy(req.payload), false);
            }
        };
        if a.payload.len() > max_payload {
            self.port_log(format_args!("ch={ch} {} short response capacity {capacity:#x} < {:#x}", a.request.name(), epic::IPCX_HEADER + a.payload.len()));
            return (epic::IO_RETURN_BAD_ARGUMENT, bounded_copy(req.payload), false);
        }
        self.port_log(format_args!("ch={ch} {} arg={:#x} -> {:#x}", a.request.name(), word64(req.payload, 0x10), word64(&a.payload, 0x10)));
        let mut status = a.status;
        let mut payload = a.payload;
        let mut activated = false;
        if let Some(action) = a.action {
            if self.phy_action(ch, action) {
                if let Some(p) = self.ports.iter_mut().find(|p| p.0 == ch) {
                    p.1.commit(action);
                }
                activated = action == PhyAction::Activate;
                if activated { self.watch.activated = Some(ch); }
                if action == PhyAction::Deactivate { self.watch.deactivated += 1; }
            } else {
                status = epic::IO_RETURN_UNSUPPORTED;
                let off = a.request.status_offset();
                if off + 4 <= payload.len() {
                    payload[off..off + 4].copy_from_slice(&status.to_le_bytes());
                }
            }
        }
        match a.event {
            Some(PortEvent::DeviceNotResponding) => self.watch.not_responding += 1,
            Some(PortEvent::LinkConfigurationChanged) => self.watch.link_changes += 1,
            _ => {}
        }
        (status, payload, activated)
    }

    fn phy_action(&mut self, ch: u16, action: PhyAction) -> bool {
        let hpd = self.hpd_level();
        let Some(bus) = self.phy.as_mut() else { return true };
        let result = match action {
            PhyAction::Activate => dptx_phy::activate(bus, LANES).and_then(|()| {
                dptx_phy::calibrate_impedance(bus).map(|code| format!("impedance Ok({code:x})"))
            }),
            // Both port channels share the PHY: it stays powered until teardown.
            PhyAction::Deactivate => Ok(String::from("PHY left powered")),
            PhyAction::SetLinkRate(0) => Ok(String::from("rate 0, PLL unchanged")),
            PhyAction::SetLinkRate(rate) => {
                match dptx_phy::set_link_rate(bus, rate, self.watch.downspread) {
                    Ok(row) => Ok(format!("{row:x?}")),
                    Err(dptx_phy::PhyError::Timeout(what)) if what == "PLL lock" => {
                        for i in 0..4u32 {
                            let off = 0x5010 + i * dptx_phy::LANE_STRIDE;
                            let v = bus.read(Block::Phy, off);
                            bus.write(Block::Phy, off, (v & !(0x7 << 27)) | (3 << 27));
                        }
                        let c0 = bus.read(Block::Phy, 0x4000);
                        bus.write(Block::Phy, 0x4000, c0 | 0x0100_0000 | 0x0200_0000 | 0x40);
                        let c4 = bus.read(Block::Phy, 0x4004);
                        bus.write(Block::Phy, 0x4004, c4 | 0x8);
                        bus.write(Block::Phy, 0x4004, (c4 | 0x8) & !0x1);
                        let r1008 = bus.read(Block::Phy, 0x1008);
                        let r1014 = bus.read(Block::Phy, 0x1014);
                        Ok(format!("soft-pll rate={rate:#x} 1008={r1008:#x} 1014={r1014:#x}"))
                    }
                    Err(e) => Err(e),
                }
            }
            PhyAction::SetLanes(n) => dptx_phy::set_active_lanes(bus, n).map(|()| String::new()),
            PhyAction::SetDownspread(on) => {
                self.watch.downspread = on;
                Ok(String::new())
            }
        };
        let snap = bus.snapshot();
        let bus_ok = bus.ok();
        let _ = writeln!(LogWriter, "[disp] dptx-phy ch={ch} {action:x?}: {result:x?} hpd={hpd:?} [pwr,src,lane0,aux,aux0c,aux408]={snap:x?}");
        if !bus_ok {
            self.fail_static("dptx-phy MMIO bus fault");
        }
        result.is_ok() && bus_ok
    }

    fn response(&mut self, ep: u8, channel: u16, correlation: u8, status: u32, cmd: u32, payload: Vec<u8>) {
        let idx = self.pending.iter().rposition(|p| p.ep == ep && p.channel == channel && p.correlation == correlation && p.reply.is_none());
        let what = idx.map_or("unmatched", |i| self.pending[i].what);
        let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={channel} response {what} cmd={cmd} corr={correlation} status={status:#x} p10={:#x} p20={:#x}",
            word64(&payload, 0x10), word64(&payload, 0x20));
        if let Some(i) = idx {
            if self.pending[i].tracked {
                self.pending[i].reply = Some((status, payload));
            } else {
                self.pending.swap_remove(i);
            }
        }
    }

    fn command(&mut self, ep: u8, channel: u16, cmd: u32, flags: u16, payload: &[u8], what: &'static str, tracked: bool) -> Option<u8> {
        let i = self.svc_index(ep)?;
        let token = self.svcs[i].services.iter().find(|s| s.channel == channel).map_or(0, |s| s.token);
        self.correlation = self.correlation.wrapping_add(1).max(1);
        let correlation = self.correlation;
        let Some(pkt) = epic::try_encode_command(0, &epic::Command { channel, token, correlation, cmd, flags, payload }) else {
            let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={channel} {what}: encode OOM");
            return None;
        };
        if let Err(e) = self.send_v2_retry(i, pkt) {
            let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={channel} {what} send {e:?}");
            return None;
        }
        if self.pending.len() >= 64 {
            self.pending.retain(|p| p.tracked);
        }
        if self.pending.len() >= 64 || self.pending.try_reserve(1).is_err() {
            let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={channel} {what}: pending table full or OOM");
            return None;
        }
        self.pending.push(Pending { ep, channel, correlation, what, tracked, reply: None });
        Some(correlation)
    }

    fn port_command(&mut self, channel: u16, c: ApPortCommand) -> Option<u8> {
        self.command(dcp::EP_DPTX, channel, c.cmd(), c.flags(), &c.payload(), c.name(), false)
    }

    /// Sends `c` on port channel `channel` and decodes its reply: `(envelope status, reply)`.
    fn port_call(&mut self, channel: u16, c: ApPortCommand) -> Option<(u32, PortReply)> {
        let corr = self.command(dcp::EP_DPTX, channel, c.cmd(), c.flags(), &c.payload(), c.name(), true);
        let reply = self.wait(dcp::EP_DPTX, channel, corr, 400 * MS);
        let decoded = reply.as_ref().and_then(|(status, payload)| Some((*status, c.decode_reply(payload)?)));
        let _ = writeln!(LogWriter, "[disp] port ch={channel} {}: (envelope, reply)={decoded:x?} replied={}", c.name(), reply.is_some());
        decoded
    }

    /// Powers port unit `channel`, validates the `dptx-phy` HDMI route and connects it (§10.3).
    /// M4 `dcpext0:dcpdptx-port-epic:0` requires `role = 0` (`0x0000_8040_0006_0100`); `role = 1`
    /// fails `ValidateConnection` with `0xe000_02c2`.
    fn connect_port(&mut self, channel: u16) {
        let route = PortAttributes { role: 0, ..PortAttributes::dptx(PORT_TYPE_HDMI, 0) };
        let ok = |r: Option<(u32, PortReply)>| r.is_some_and(|(status, reply)| reply.is_ok(status));
        let _ = self.port_call(channel, ApPortCommand::ValidateConnection(route));
        if !ok(self.port_call(channel, ApPortCommand::ConnectTo(route))) {
            let _ = writeln!(LogWriter, "[disp] port ch={channel}: ConnectTo failed");
        }
        if !ok(self.port_call(channel, ApPortCommand::SetPowerState(true))) {
            let _ = writeln!(LogWriter, "[disp] port ch={channel}: power-on not confirmed");
        }
    }

    fn wait(&mut self, ep: u8, channel: u16, corr: Option<u8>, ns: u64) -> Option<(u32, Vec<u8>)> {
        let corr = corr?;
        self.run_until(ns, |h| h.pending.iter().any(|p| p.ep == ep && p.channel == channel && p.correlation == corr && p.reply.is_some()));
        let idx = self.pending.iter().position(|p| p.ep == ep && p.channel == channel && p.correlation == corr)?;
        self.pending.swap_remove(idx).reply
    }

    fn run_until(&mut self, ns: u64, done: impl Fn(&Self) -> bool) -> bool {
        let start = TimerClock.now_ns();
        loop {
            if done(self) { return true; }
            if self.fault.is_some() || self.deadline_expired() || TimerClock.now_ns().wrapping_sub(start) >= ns {
                if self.deadline_expired() {
                    self.fail(String::from("hub operation deadline exceeded"));
                }
                return done(self);
            }
            if !self.pump() { TimerClock.wait(20_000); }
        }
    }

    fn open(&mut self, ep: u8, channel: u16) -> bool {
        let Some(i) = self.svc_index(ep) else { return false };
        let Some(s) = self.svcs[i].services.iter().find(|s| s.channel == channel) else { return false };
        let (token, name) = (s.token, s.name.clone());
        let Some(pkt) = epic::try_encode_open(0, channel, token, true) else {
            let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={channel} open \"{name}\" encode OOM");
            return false;
        };
        let sent = self.send_v2_retry(i, pkt);
        let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={channel} open \"{name}\" {sent:?}");
        sent.is_ok()
    }

    fn start_endpoints(&mut self) -> bool {
        for ep in PORT_ENDPOINTS {
            if !self.kit.has_endpoint(ep) { continue; }
            if let Err(e) = self.kit.start_endpoint(ep) {
                self.fail(format!("start ep={ep:#x}: {e:?}"));
                return false;
            }
            let port = AfkPort { ep, fw: self.fw.clone(), index: None, inbox: VecDeque::new(), outbox: VecDeque::new() };
            let mut afk = AfkEndpoint::new(port);
            afk.set_v2(true);
            let started = afk.start();
            self.svcs.push(Svc {
                ep,
                afk,
                ready: false,
                init_done: false,
                broken: started.is_err(),
                ool_seen: false,
                services: Vec::new(),
                pending_v2: VecDeque::new(),
            });
        }
        let all = self.run_until(800 * MS, |h| h.svcs.iter().all(|s| s.init_done || s.broken));
        // Service publications follow the channel-0 handshake.
        self.run_until(150 * MS, |h| {
            [(EP_AV_CONTROLLER, 4), (EP_SAC, usize::from(HDMI_UFP == 0)), (dcp::EP_DPTX, 2), (EP_HDCP, 2)].iter()
                .all(|&(ep, n)| h.svc_index(ep).is_some_and(|i| h.svcs[i].services.len() >= n))
        });
        let summary: Vec<_> = self.svcs.iter().map(|s| (s.ep, s.init_done, s.services.len())).collect();
        let _ = writeln!(LogWriter, "[disp] hdmi: AFK up={all} (ep, init_done, services)={summary:x?}");
        all
    }

    /// Opens one unit's services and sends their first commands (§6.3, §10.3). The pipe
    /// announces two port units that share the single `dptx-phy` AUX channel, so only unit `:0`
    /// (or the lowest channel) of each kind opens. Order matters (owned-board telemetry):
    /// powering an AV controller starts the DCP's negotiation on its port channel, and only on
    /// one already open. So the port channel opens and connects first, then HDCP, SAC and the DP
    /// controller, and the AV controller (with its power-on) last. The device, link service and
    /// interface endpoints stay unopened.
    fn open_services(&mut self) {
        let rank = |ep: u8, name: &str| match ep {
            dcp::EP_DPTX if name.contains("dcpdptx-port-epic") => 0,
            EP_HDCP => 1,
            EP_SAC => 2,
            EP_AV_CONTROLLER if name.contains("dcpdp-controller") => 3,
            EP_AV_CONTROLLER if name.contains("dcpav-controller") => 4,
            _ => 5,
        };
        // `dispext0:dcpdptx-port-epic:0` is unit 0.
        let unit = |name: &str| name.rsplit(':').next().and_then(|u| u.parse::<u32>().ok()).unwrap_or(u32::MAX);
        let mut chosen = [None::<((u32, u16), u8)>; 5];
        for s in &self.svcs {
            for v in &s.services {
                let key = (unit(&v.name), v.channel);
                if let Some(slot) = chosen.get_mut(rank(s.ep, &v.name)) {
                    if slot.is_none_or(|(best, _)| key < best) {
                        *slot = Some((key, s.ep));
                    }
                }
            }
        }
        for (rank, pick) in chosen.into_iter().enumerate() {
            let Some(((_, ch), ep)) = pick else { continue };
            let first: Option<(u32, u16, Vec<u8>, &'static str)> = match rank {
                1 => try_arg_payload(0x20, 0).map(|p| (HDCP_FUSE_MASK, HDCP_FLAGS, p, "HDCP off")),
                2 => Some((SAC_BOOT_COMPLETE, 0, vec![0; 0x10], "SAC boot complete")),
                4 => try_arg_payload(0x20, 1).map(|p| (AV_SET_POWER, 0, p, "controller power on")),
                _ => None,
            };
            if !self.open(ep, ch) {
                self.fail(format!("ep={ep:#x} ch={ch} open failed"));
                return;
            }
            if self.opened_channels.try_reserve(1).is_ok() {
                self.opened_channels.push((ep, ch));
            }
            if rank == 0 {
                self.opened_port = Some(ch);
                self.connect_port(ch);
            } else if rank == 4 {
                self.opened_av = Some(ch);
            }
            if let Some((cmd, flags, payload, what)) = first {
                let corr = self.command(ep, ch, cmd, flags, &payload, what, true);
                if self.wait(ep, ch, corr, 400 * MS).is_none() {
                    let _ = writeln!(LogWriter, "[disp] ep={ep:#x} ch={ch} {what}: no response");
                }
            }
        }
    }

    /// Lets the DCP drive the connected port: an `Activate` powers the PHY and reports the
    /// hot-plug line (see [`Self::request`]); then link training, or `DeviceNotResponding`
    /// while the sink's AUX channel stays silent, or a `Deactivate` if the route was refused.
    fn watch_port(&mut self) {
        self.run_until(2_000 * MS, |h| h.watch.not_responding >= 3 || h.watch.link_changes >= 2);
        let w = &self.watch;
        let _ = writeln!(LogWriter, "[disp] port watch: activated={:?} deactivated={} not_responding={} link_changes={} hpd={:?}",
            w.activated, w.deactivated, w.not_responding, w.link_changes, self.hpd_level());
    }

    /// Bounded drain while `shutting_down` is false for endpoints not yet closed, verifying
    /// outbound room and empty `I2A` so a `0xc0` post never blocks behind an unsolicited `0xc1`.
    fn drain_before_post(&mut self, deadline: u64) -> bool {
        let r = self.kit.mailbox().regs();
        loop {
            let (mbox_empty, moved) = self.pump_step();
            if self.fault.is_some() || self.svcs.iter().any(|s| s.broken) {
                return false;
            }
            let pending_empty = self.svcs.iter().all(|s| s.pending_v2.is_empty());
            let i2a_empty = (self.kit.mailbox().mmio().r32(r.i2a_control) & mailbox::CONTROL_EMPTY) != 0;
            if mbox_empty && !moved && pending_empty && self.kit.mailbox().can_send() && i2a_empty {
                return true;
            }
            if TimerClock.now_ns().wrapping_sub(deadline) < (1u64 << 63) {
                self.fail(String::from("AFK pre-shutdown drain timed out"));
                return false;
            }
            if !moved {
                TimerClock.wait(50_000);
            }
        }
    }

    fn close_channel(&mut self, ep: u8, ch: u16) {
        if let Some(i) = self.svc_index(ep) {
            if let Some(token) = self.svcs[i].services.iter().find(|s| s.channel == ch).map(|s| s.token) {
                if let Some(pkt) = epic::try_encode_open(0, ch, token, false) {
                    let _ = self.send_v2_retry(i, pkt);
                }
            }
        }
    }

    /// `AFK_SHUTDOWN` per endpoint sequentially (`drain_before_post` -> `0xc0` -> wait `0xc1`).
    fn shutdown_endpoints(&mut self) -> bool {
        let ok = self.shutdown_endpoints_inner();
        self.deadline_ns = None;
        ok
    }

    fn shutdown_endpoints_inner(&mut self) -> bool {
        let start = TimerClock.now_ns();
        let pre_deadline = start.wrapping_add(200 * MS);
        self.deadline_ns = Some(pre_deadline);
        if !self.drain_before_post(pre_deadline) {
            return false;
        }
        let mut expected = 0usize;
        let ack_deadline = TimerClock.now_ns().wrapping_add(600 * MS);
        self.deadline_ns = Some(ack_deadline);
        for i in 0..self.svcs.len() {
            if self.svcs[i].afk.shared().is_none() {
                // An endpoint that entered startup but stalled before GETBUF (or lost shared)
                // never completed AFK lifecycle cleanly.
                if self.svcs[i].broken || self.svcs[i].ready || self.svcs[i].afk.state() != dcp::AfkState::Off {
                    self.svcs[i].broken = true;
                    let ep = self.svcs[i].ep;
                    self.fail(format!("ep={ep:#x} AFK incomplete before shutdown (state={:?})", self.svcs[i].afk.state()));
                    return false;
                }
                continue;
            }
            if !self.drain_before_post(ack_deadline) {
                return false;
            }
            if self.svcs[i].broken || self.svcs[i].afk.shutdown().is_err() {
                self.svcs[i].broken = true;
                return false;
            }
            expected += 1;
            if !self.flush() {
                return false;
            }
            let stopped = self.run_until(600 * MS, |h| h.svcs[i].afk.shared().is_none() || h.svcs[i].broken || h.fault.is_some());
            if !stopped || self.fault.is_some() || self.svcs[i].broken || self.svcs[i].afk.shared().is_some() {
                return false;
            }
            let ep = self.svcs[i].ep;
            if self.kit.stop_endpoint(ep).is_err() {
                self.svcs[i].broken = true;
                return false;
            }
        }
        if self.link_started && self.kit.is_started(dcp::EP_DCPLINK) {
            if self.kit.stop_endpoint(dcp::EP_DCPLINK).is_err() {
                self.fail_static("stop EP_DCPLINK failed");
                return false;
            }
        }
        if self.fault.is_none() && !self.svcs.iter().any(|s| s.broken) {
            // Drain any mailbox activity trailing the 64th word (e.g. a late `D001` on `EP_DCPLINK`
            // behind the final `0xc1`) while `link_closed` is armed.
            let drain_start = TimerClock.now_ns();
            self.deadline_ns = Some(drain_start.wrapping_add(50 * MS));
            loop {
                let (mbox_empty, moved) = self.pump_step();
                if self.fault.is_some() || self.svcs.iter().any(|s| s.broken) {
                    break;
                }
                if mbox_empty && !moved {
                    break;
                }
                if TimerClock.now_ns().wrapping_sub(drain_start) >= 50 * MS {
                    self.fail(String::from("AFK post-shutdown drain timed out"));
                    break;
                }
            }
        }
        let left: Vec<_> = self.svcs.iter().filter(|s| s.afk.shared().is_some() || s.broken).map(|s| s.ep).collect();
        let _ = writeln!(LogWriter, "[disp] hdmi: AFK shutdown ({expected}), still holding/broken: {left:x?} fault={:?}", self.fault);
        self.fault.is_none() && left.is_empty()
    }

    /// Logs the printable strings of the firmware's crash record (owned-board telemetry).
    fn crash_text(&self, log_iova: u64) {
        let Some((_, bytes)) = self.kit.crashlog_buf() else { return };
        let mut run = String::new();
        let flush = |run: &mut String| {
            if run.len() >= 12 { let _ = writeln!(LogWriter, "[disp] crash: {run}"); }
            run.clear();
        };
        for off in (0..bytes as u64).step_by(DART_PAGE_SIZE as usize) {
            let Some((pa, ..)) = self.fw.borrow().dart.translate(log_iova + off) else { break };
            let va = super::super::apple_mmu::map_mmio_16k(pa, DART_PAGE_SIZE, PteFlags::KernelRw);
            let Some(va) = va else { break };
            for i in 0..DART_PAGE_SIZE {
                // SAFETY: `va` maps one whole DART page of the firmware's crash buffer.
                let c = unsafe { core::ptr::read_volatile((va + i) as *const u8) };
                if (0x20..0x7f).contains(&c) && run.len() < 200 { run.push(c as char); } else { flush(&mut run); }
            }
        }
        flush(&mut run);
    }

    fn firmware_log(&mut self, index: u8) {
        if self.fw_lines >= FIRMWARE_LOG_LINES { return; }
        let state = self.fw.borrow();
        let Some(buf) = state.syslog.map(|i| &state.buffers[i]) else { return };
        let at = usize::from(index) * SYSLOG_ENTRY;
        if at + SYSLOG_ENTRY > buf.len() { return; }
        let mut e = [0u8; SYSLOG_ENTRY];
        buf.read(at, &mut e);
        drop(state);
        self.fw_lines += 1;
        let _ = writeln!(LogWriter, "[disp] fw: {} ({})", text(&e[0x20..]), text(&e[8..0x20]));
    }
}

fn earlier_deadline(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if y.wrapping_sub(x) < (1u64 << 63) { x } else { y }),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// The DCPLink port: words through the hub, records in the `0xc0000` shared buffer.
struct LinkIo {
    hub: Rc<RefCell<Hub>>,
    fw: Rc<RefCell<FwDmaState>>,
    checks: Rc<Vec<DartCheck>>,
    index: usize,
    pump_deadline_ns: Option<u64>,
}
impl LinkIo {
    fn with<R>(&self, f: impl FnOnce(&AppleDmaBuf) -> R) -> Option<R> {
        (!apple_hw::serror_pending()).then(|| f(&self.fw.borrow().buffers[self.index]))
    }
    fn hub_faulted(hub: &Hub, checks: &[DartCheck]) -> bool {
        hub.fault.is_some()
            || hub.ool_seen
            || hub.link_closed
            || hub.kit.state() != BootState::Running
            || hub.kit.mailbox().mmio().session_fault.get()
            || hub.phy.as_ref().is_some_and(|p| !p.ok())
            || hub.svcs.iter().any(|s| s.broken || s.ool_seen)
            || !hub.kit.mailbox().mmio().ok()
            || checks.iter().any(|c| c.fault().is_some())
    }
}
impl SharedMem for LinkIo {
    fn read(&self, off: usize, dst: &mut [u8]) { let _ = self.with(|b| b.read(off, dst)); }
    fn write(&mut self, off: usize, src: &[u8]) { let _ = self.with(|b| b.write(off, src)); }
    fn r32(&self, off: usize) -> u32 { self.with(|b| b.r32(off)).unwrap_or(u32::MAX) }
    fn w32(&mut self, off: usize, v: u32) { let _ = self.with(|b| b.w32(off, v)); }
}
impl LinkPort for LinkIo {
    fn send(&mut self, w: u64) -> core::result::Result<(), LinkError> {
        let mut hub = self.hub.borrow_mut();
        let prev = hub.deadline_ns;
        let d = self.pump_deadline_ns.unwrap_or_else(|| TimerClock.now_ns().wrapping_add(POST_WAIT_NS));
        hub.deadline_ns = earlier_deadline(prev, Some(d));
        if !hub.wait_can_send_bounded() {
            hub.deadline_ns = prev;
            return Err(LinkError::Timeout);
        }
        let res = hub.kit.send(dcp::EP_DCPLINK, w).map_err(|_| LinkError::Send);
        hub.deadline_ns = prev;
        res
    }
    fn recv(&mut self) -> Option<u64> {
        let mut hub = self.hub.borrow_mut();
        let prev = hub.deadline_ns;
        let deadline = earlier_deadline(prev, self.pump_deadline_ns)
            .unwrap_or_else(|| TimerClock.now_ns().wrapping_add(50 * MS));
        hub.deadline_ns = Some(deadline);
        while hub.link_words.is_empty() && hub.fault.is_none() {
            if TimerClock.now_ns().wrapping_sub(deadline) < (1u64 << 63) {
                hub.fail_static("mailbox busy while draining DCPLink");
                break;
            }
            let (mbox_empty, moved) = hub.pump_step();
            if mbox_empty && !moved {
                break;
            }
        }
        hub.deadline_ns = prev;
        hub.link_words.pop_front()
    }
    fn now_ns(&self) -> u64 { TimerClock.now_ns() }
    fn idle(&mut self) { TimerClock.wait(20_000); }
    fn faulted(&self) -> bool {
        let hub = self.hub.borrow();
        Self::hub_faulted(&hub, &self.checks)
    }
    fn can_send_now(&self) -> bool {
        let hub = self.hub.borrow();
        !Self::hub_faulted(&hub, &self.checks) && hub.kit.mailbox().can_send()
    }
    fn set_pump_deadline(&mut self, deadline_ns: Option<u64>) {
        self.pump_deadline_ns = deadline_ns;
    }
}

/// A scanout buffer, mapped in `dart-disp` (scanout) and `dart-dcp` (firmware), §5.1.
struct Frame {
    buf: AppleDmaBuf,
    len: u64,
    disp_iova: u64,
    dcp_iova: u64,
    width: u32,
    height: u32,
    stride: u32,
    slot: usize,
    surface_id: u32,
    /// Names the memory for the whole session; the boot swapchain's ids are its slots.
    id: u32,
}

impl Frame {
    fn handoff(&self) -> HdmiScanoutHandoff {
        HdmiScanoutHandoff {
            phys_addr: self.buf.bus(),
            disp_iova: self.disp_iova,
            dcp_iova: self.dcp_iova,
            width: self.width,
            height: self.height,
            stride: self.stride,
            format: PixelFormat::Bgrx8888,
        }
    }
}

/// A framebuffer being drawn and copied into DMA memory over several scanout ticks. No DART
/// maps it yet, so the DCP cannot see it and it may be freed at any point.
struct FrameBuild { pixels: Vec<u32>, chunk: Vec<u8>, buf: Option<AppleDmaBuf>, copied: usize, width: u32, height: u32, stride: u32 }

/// The framebuffer the DCP scans out, once a `D590` reported it displayed (§8.4): it stays
/// allocated and mapped at these addresses until a later swap replaces it or teardown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdmiScanoutHandoff {
    pub phys_addr: u64,
    pub disp_iova: u64,
    pub dcp_iova: u64,
    pub width: u32,
    pub height: u32,
    /// Bytes per row.
    pub stride: u32,
    pub format: PixelFormat,
}

/// One buffer of the live swapchain.
#[derive(Clone, Copy)]
pub struct HdmiSwapchainBuffer {
    pub slot: usize,
    /// Names the memory for the whole session: the renderer maps each id once.
    pub id: u32,
    pub fb: HdmiScanoutHandoff,
}

/// What the renderer can take of a swapchain buffer.
#[derive(Clone, Copy)]
pub struct HdmiBufferLimits {
    /// Its memory ends at or below this address.
    pub pa_limit: u64,
    /// Buffer ids stay below this count.
    pub ids: u32,
}

/// How a runtime mode change ended.
#[derive(Clone, Copy)]
pub struct HdmiModeResult {
    /// An `APPLE_SET_MODE_*` code.
    pub code: i32,
    /// The renderer draws another swapchain from now on.
    pub new_swapchain: bool,
}

/// A swapchain buffer of another frame size than the live swapchain. It is in no DART and
/// stays allocated: the renderer's mapping of it lasts the session.
struct IdleBuffer { buf: AppleDmaBuf, id: u32, width: u32, height: u32 }

/// A runtime mode change in flight; [`iomfb::ModeSwitch`] orders its calls.
struct ModeChange {
    seq: iomfb::ModeSwitch,
    previous: (iomfb::ColorMode, iomfb::Timing),
    target: (iomfb::ColorMode, iomfb::Timing),
    /// The target draws frames of another size, so a swapchain of its own.
    own_swapchain: bool,
    /// What is left of that swapchain here; the rest is with the DCP.
    next: Vec<Frame>,
    limits: HdmiBufferLimits,
    /// The newest swap posted for the change.
    last_swap: Option<u32>,
    /// The renderer's buffers are back with the display.
    withdrawn: bool,
    /// Its queued frames are shown until then.
    drain_until: u64,
    /// A session that cannot post is given up on then.
    give_up: u64,
}

/// One DART instance's error registers. Any observed nonzero/unreadable fault stays latched.
struct DartCheck { name: &'static str, regs: Regs, baseline: (u32, u64), latched: Cell<Option<(u32, u64)>> }
impl DartCheck {
    fn map(node: &DtbNode) -> Result<Vec<Self>> {
        let mut checks = Vec::new();
        for name in ["dart-dcp", "dart-dcp-blk", "dart-disp", "dart-disp-blk"] {
            let Some(range) = node.reg_by_name(name) else { continue };
            let Ok(win) = Window::map(Some(range), 0x200) else {
                apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
                return Err(Fault::Pinned("DART error registers unmappable; kexec disabled"));
            };
            let regs = win.regs;
            let mut c = Self { name, regs, baseline: (0, 0), latched: Cell::new(None) };
            let Some(base) = c.read() else {
                apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
                return Err(Fault::Pinned("DART error registers unreadable; kexec disabled"));
            };
            if base.0 != 0 {
                apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
                let _ = writeln!(LogWriter, "[disp] hdmi: pre-existing DART fault {}={base:x?}", c.name);
                return Err(Fault::Pinned("DART had pre-existing fault; kexec disabled"));
            }
            c.baseline = base;
            checks.push(c);
        }
        Ok(checks)
    }
    fn read(&self) -> Option<(u32, u64)> {
        let r = |off| self.regs.read(off).ok();
        Some((r(dart::ERROR)?, u64::from(r(dart::ERROR_ADDR_HI)?) << 32 | u64::from(r(dart::ERROR_ADDR_LO)?)))
    }
    /// Any nonzero error status (or unreadable registers) is permanently latched as a fault.
    fn fault(&self) -> Option<(u32, u64)> {
        if let Some(f) = self.latched.get() {
            return Some(f);
        }
        let res = match self.read() {
            Some((0, _)) => None,
            Some(now) => Some(now),
            None => Some((u32::MAX, 0)),
        };
        if let Some(f) = res {
            self.latched.set(Some(f));
        }
        res
    }
}

pub(super) struct Wiring<'a> { pub phy: Option<DtbNode<'a>>, pub hpd: Option<DtbNode<'a>>, pub aux_wa: bool }

/// Each phase carries `modes`, the `mode_generation` its mode was chosen from: any later mode
/// export abandons the frame.
enum ScanoutPhase {
    Idle,
    ProbePower { color: iomfb::ColorMode, timing: iomfb::Timing, modes: u32 },
    WaitPostMode { deadline_ns: u64, color: iomfb::ColorMode, timing: iomfb::Timing, modes: u32 },
    AllocMapFrame { color: iomfb::ColorMode, timing: iomfb::Timing, modes: u32 },
    BuildFrame { build: FrameBuild, modes: u32 },
    SwapBegin { frame: Frame, modes: u32 },
    SwapStart { frame: Frame, modes: u32 },
    SwapSubmit { frame: Frame, swap_id: u32, start_status: u32, modes: u32 },
    WaitComplete { deadline_ns: u64 },
}

pub(super) struct Live {
    hub: Rc<RefCell<Hub>>,
    asc: Regs,
    fw: Rc<RefCell<FwDmaState>>,
    scan: Rc<RefCell<Stream>>,
    scan16: Rc<RefCell<Option<Stream>>>,
    scan_l2: [Option<Regs>; 2],
    dart_disp_regs: Option<Regs>,
    link: Option<DcpLink<LinkIo>>,
    iomfb: IomfbState,
    swaps: SwapTracker<Frame>,
    /// Persistent off-screen swapchain buffers retired by a newer `D590` and ready for reuse.
    free_frames: Vec<Frame>,
    /// Cached descriptors for the 2-buffer persistent HDMI swapchain (`[slot0, slot1]`).
    swapchain_buffers: Option<[HdmiScanoutHandoff; 2]>,
    swapchain_enabled: bool,
    tearing_down: bool,
    flip_modes: Option<u32>,
    /// The mode export [`Self::follow_mode_export`] last weighed.
    export_seen: Option<u32>,
    /// Why presents are held, and the swap in flight's `D590`.
    watch: PresentWatch,
    flips_submitted: u64,
    flips_completed: u64,
    /// Buffers whose mapping state is uncertain: freed only after both DARTs are released.
    retained: Vec<AppleDmaBuf>,
    checks: Rc<Vec<DartCheck>>,
    /// The `dptx-phy` state the boot firmware left, restored at teardown (§10.1).
    phy_boot: Option<PhySnapshot>,
    handoff: Option<HdmiScanoutHandoff>,
    rtkit_ok: bool,
    iomfb_ok: bool,
    /// `active_generation` at `A414` confirmation if startup proved the pipe stayed unpowered.
    stayed_off_gen: Option<u32>,
    unusable_exports: Option<(u32, u32)>,
    scanout: ScanoutPhase,
    scanout_ready_ns: u64,
    status: &'static str,
    displayed: bool,
    output_width: u32,
    output_height: u32,
    attempts: u32,
    last_poll: u64,
    /// The last [`Self::step_scanout`] left a phase running, which advances on the timer.
    stepping: bool,
    rx_irq: Option<RxIrq>,
    /// The pace of a mailbox without an interrupt.
    unrouted: IrqTrust,
    /// The colour mode and timing of the last `A413` the pipe runs.
    mode: Option<(iomfb::ColorMode, iomfb::Timing)>,
    change: Option<ModeChange>,
    /// How the last runtime mode change ended, until [`Self::take_mode_result`].
    change_result: Option<HdmiModeResult>,
    /// Counts runtime mode changes that were applied.
    mode_changes: u32,
    idle: Vec<IdleBuffer>,
    /// The next unused swapchain buffer id.
    next_buffer: u32,
    /// One bit per [`DISP_SLOTS`] address a frame is, or may still be, mapped at.
    disp_slots: u8,
}

/// The 16 KiB `dart-disp` leaf table at `pa`: a carveout maps uncached; a table in usable RAM
/// (which `Regs::map_flags` refuses) goes through the cacheable direct map, flagged `true`.
fn map_table_window(pa: u64) -> (Regs, bool) {
    match Regs::map_flags(pa, 0x4000, PteFlags::NormalNcDma) {
        Ok(regs) => (regs, false),
        Err(_) => (Regs::from_va(crate::arch::arm64::mmu::phys_to_virt(pa), 0x4000), true),
    }
}

/// Sets bit 1 on every valid leaf PTE across all 32 MiB `dart-disp` L2 slots spanned by
/// `[iova, iova + len)` (SIDs 0 and 16), then invalidates the DART TLB for SIDs 0, 16 and 18.
/// Leaf tables in usable RAM are written through the cacheable direct map and cleaned to the point
/// of coherency, since the DART does not snoop CPU caches.
fn set_disp_pte_bit1(scan_l2: &[Option<Regs>; 2], dart_disp_regs: Option<Regs>, iova: u64, len: u64) -> apple_hw::Result<()> {
    if len == 0 {
        return Ok(());
    }
    let dregs = dart_disp_regs.ok_or("dart-disp TLB registers unavailable")?;
    let first_slot = ((iova >> 25) & 0x7ff) as u32;
    let last_slot = ((iova.saturating_add(len - 1) >> 25) & 0x7ff) as u32;
    for slot in first_slot..=last_slot {
        for (i, l2) in scan_l2.iter().enumerate() {
            let Some(l2) = l2 else { continue };
            let Ok(entry) = l2.read64(slot * 8) else { continue };
            if entry & 1 == 0 { continue; }
            let lpa = (entry & 0x0000_003f_ffff_fc00) << 4;
            let (ltbl, direct_map) = map_table_window(lpa);
            let mut updated = 0usize;
            for idx in 0..2048u32 {
                if let Ok(le) = ltbl.read64(idx * 8) {
                    if le & 1 != 0 && le & 2 == 0 && ltbl.write64(idx * 8, le | 2).is_ok() {
                        updated += 1;
                    }
                }
            }
            if direct_map { apple_hw::dma_sync(ltbl.va(), 0x4000); }
            let _ = writeln!(LogWriter, "[disp] hdmi: pte bit1 l2[{i}] iova={iova:#x} len={len:#x} slot={slot} lpa={lpa:#x} direct_map={direct_map} updated={updated}");
        }
    }
    let idle = || poll_bounded(
        || TimerClock.now_ns(), apple_dart::dart::TLB_TIMEOUT_NS, 100_000,
        || {
            let cmd = dregs.read(t8110::TLB_CMD).map_err(|_| PollError::BusFault)?;
            Ok((cmd & t8110::TLB_CMD_BUSY == 0).then_some(()))
        },
        core::hint::spin_loop,
    ).map_err(|_| "dart-disp TLB invalidation failed");
    for sid in [0, 16, 18] {
        idle()?;
        dregs.write(t8110::TLB_CMD, dart::flush_sid(sid))?;
        idle()?;
    }
    Ok(())
}

/// Readies the `dptx-phy` for `dcpext0` before the DCP boots (§10.3): power groups to `0x333`,
/// source select, tunables, then activation and impedance calibration, so the AUX channel is
/// live when the DCP first probes it. Returns the state to restore at teardown; on failure the
/// PHY is restored at once.
fn prepare_phy(bus: &mut PhyRegs, aux_wa: bool) -> Result<PhySnapshot> {
    let saved = dptx_phy::snapshot(bus).map_err(|_| "dptx-phy unreadable")?;
    let prepared = dptx_phy::power_up(bus).and_then(|power| {
        dptx_phy::select_source(bus, HDMI_SOURCE)?;
        dptx_phy::apply_tunables(bus, aux_wa)?;
        dptx_phy::activate(bus, LANES)?;
        Ok((power, dptx_phy::calibrate_impedance(bus)?))
    });
    let snap = bus.snapshot();
    let _ = writeln!(LogWriter, "[disp] dptx-phy prepared (power, impedance)={prepared:x?} boot (src, power)=({:#x}, {:#x}) aux_workaround={aux_wa} [pwr,src,lane0,aux,aux0c,aux408]={snap:x?}",
        saved.source, saved.power);
    checked(Ok(()))?;
    if prepared.is_err() {
        restore_phy(bus, &saved);
        return Err("dptx-phy preparation failed".into());
    }
    Ok(saved)
}

/// Puts the `dptx-phy` back as [`prepare_phy`] found it; the DCP must be quiesced (§10.1).
fn restore_phy(bus: &mut PhyRegs, saved: &PhySnapshot) -> bool {
    let restored = dptx_phy::restore(bus, saved);
    let snap = bus.snapshot();
    let _ = writeln!(LogWriter, "[disp] dptx-phy restored: writes={restored:x?} [pwr,src,lane0,aux,aux0c,aux408]={snap:x?}");
    restored.is_ok()
}

impl Live {
    pub(super) fn status(&self) -> &'static str { self.status }

    pub(super) fn scanout(&self) -> Option<HdmiScanoutHandoff> { self.handoff }

    /// The first check that keeps the session from being clean, `None` when it is.
    fn dirty(&self, hub: &Hub) -> Option<&'static str> {
        let link = self.link.as_ref();
        [
            (!self.rtkit_ok, "rtkit_boot"),
            (hub.kit.state() != BootState::Running, "rtkit_state"),
            (hub.kit.mailbox().mmio().session_fault.get(), "session_fault"),
            (!hub.kit.mailbox().mmio().ok(), "display_mmio"),
            (!hub.phy.as_ref().is_none_or(PhyRegs::ok), "phy_fault"),
            (self.iomfb.ambiguous_swap_abort, "ambiguous_swap_abort"),
            (self.iomfb.dart_faulted, "dart_faulted"),
            (self.iomfb.lifecycle_fault, "lifecycle_fault"),
            (hub.ool_seen, "ool_seen"),
            (hub.link_started && link.is_none(), "link_missing"),
            (link.is_some_and(|l| !l.is_ready()), "link_broken"),
            (link.is_some_and(|l| l.has_pending()), "link_pending"),
            (hub.fault.is_some(), "hub_fault"),
            (hub.svcs.iter().any(|s| s.broken || s.ool_seen), "service_fault"),
        ]
        .into_iter()
        .find_map(|(bad, why)| bad.then_some(why))
    }

    fn state_clean(&self, hub: &Hub) -> bool {
        self.dirty(hub).is_none()
    }

    /// Why presents and kexec are held: a dirty session or a DART fault the 1 ms sample latched.
    fn kexec_block(&self) -> Option<&'static str> {
        let hub = self.hub.borrow();
        self.dirty(&hub).or_else(|| self.checks.iter().any(|c| c.latched.get().is_some()).then_some("dart_latched"))
    }

    /// One line of the pipe's state after `what`, whatever [`DCP_QUIET`] says.
    fn log_state(&self, what: fmt::Arguments<'_>) {
        let hub = self.hub.borrow();
        let latched: Vec<_> = self.checks.iter().filter_map(|c| c.latched.get().map(|f| (c.name, f))).collect();
        let link = self.link.as_ref().map(|l| (l.is_ready(), l.is_broken(), l.depth()));
        let _ = writeln!(
            LogWriter,
            "[disp] hdmi: {what}: fault={:?} ambiguous_swap_abort={} dart_faulted={} lifecycle_fault={} link(ready,broken,depth)={link:?} \
             dart_latched={latched:x?} rtkit={:?} mmio_ok={} display_mmio_faults={} seam={} serror={} swaps(pending,outstanding,expired)=({},{},{}) \
             flips={}/{} hotplug={:x?} modes={:?}/{}",
            hub.fault, self.iomfb.ambiguous_swap_abort, self.iomfb.dart_faulted, self.iomfb.lifecycle_fault,
            hub.kit.state(), hub.kit.mailbox().mmio().ok(), super::display_mmio_faults(), apple_hw::seam_faults(), apple_hw::serror_pending(),
            self.swaps.pending(), self.swaps.outstanding(), self.swaps.expired, self.flips_completed, self.flips_submitted,
            self.iomfb.hotplug, self.flip_modes, self.iomfb.mode_generation,
        );
    }

    /// True if RTKit booted, no DART/hub/endpoint/swap fault is recorded (fresh DART sample).
    pub(super) fn can_quiesce_cleanly(&self) -> bool {
        let hub = self.hub.borrow();
        self.state_clean(&hub) && self.checks.iter().all(|c| c.fault().is_none())
    }

    /// Routine readiness check for the boot loop using the 1 ms sampled DART latch.
    pub(super) fn poll_kexec_ready(&self) -> bool {
        self.kexec_block().is_none()
    }

    /// Brings the pipe up as far as the hardware lets it. Errors only before any DMA reaches
    /// the DCP; afterwards the session is kept (degraded) so teardown can reclaim it.
    pub(super) fn start(node: &DtbNode, wiring: Wiring, fw: PtRegion, scan: PtRegion) -> Result<Self> {
        if !node.is_compatible("iop,ascwrap-v6") { return Err("unsupported ASC".into()); }
        let checks = Rc::new(DartCheck::map(node)?);
        let hpd = match wiring.hpd { Some(n) => Some(Window::map(n.reg(0), 4)?.regs), None => None };
        let mut phy = match wiring.phy { Some(n) => Some(PhyRegs::map(&n)?), None => None };
        let mut log = LogWriter;
        let scan_checks = dart_error_regs(node, 1)?;
        let asc = Window::map(node.reg_by_name("asc"), 0xc000)?.regs;
        let running = checked(asc.read(mailbox::ASC_CPU_CONTROL))? & mailbox::ASC_CPU_CONTROL_RUN != 0;
        let phy_boot = match phy.as_mut() { Some(bus) => Some(prepare_phy(bus, wiring.aux_wa)?), None => None };
        let undo_phy = |phy: &mut Option<PhyRegs>| {
            if let (Some(bus), Some(saved)) = (phy.as_mut(), phy_boot.as_ref()) { restore_phy(bus, saved); }
        };
        apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
        let scan_pt_16 = scan.start.checked_sub(0x40000).and_then(|start| {
            let regs = Regs::map_flags(start, 0x10000, PteFlags::NormalNcDma).ok()?;
            Some(PtRegion { start, end: start + 0x10000, l2: start, regs })
        });
        let scan_l2_0 = Some(scan.regs.sub((scan.l2 - scan.start) as u32, 0x4000));
        let scan_l2_16 = scan_pt_16.map(|p| p.regs);
        let dart_disp_regs = Window::map(node.reg_by_name("dart-disp"), 0x1000).ok().map(|w| w.regs);
        let scan = match attach_dart(node, 1, scan, &mut log) {
            Ok(s) => s,
            Err(e) => {
                undo_phy(&mut phy);
                return Err(e);
            }
        };
        let scan16 = scan_pt_16.and_then(|pt16| attach_dart_sids(node, 1, pt16, Some(&[16]), &mut log).ok());
        let dart = match attach_dart(node, 0, fw, &mut log) {
            Ok(d) => d,
            Err(e) => {
                undo_phy(&mut phy);
                if let Some(s16) = scan16 { let _ = restore(s16, &scan_checks, Vec::new(), &mut log); }
                restore(scan, &scan_checks, Vec::new(), &mut log)?;
                return Err(e);
            }
        };
        let fw = Rc::new(RefCell::new(FwDmaState { dart, buffers: Vec::new(), ranges: Vec::new(), alloc_count: 0, syslog: None }));
        let control = (!running).then(|| DisplayRegs::new(asc.sub(0, 0x4000)));
        let mb = DisplayRegs::new(asc.sub(0x8000, 0x4000));
        let mut kit = Kit::new(mb, MailboxKind::AscV6, control, DartBuffers(fw.clone()), TimerClock);
        let booted = boot(&mut kit, running);
        let rtkit_ok = booted.is_ok();
        if rtkit_ok {
            kit.mailbox().mmio().arm_session_monitor();
        }
        let eps: Vec<_> = (0..=u8::MAX).filter(|&ep| kit.has_endpoint(ep)).collect();
        let asc_base = node.reg_by_name("asc").map_or(0, |r| r.0);
        let _ = writeln!(LogWriter, "[disp] hdmi: ufp={HDMI_UFP} asc={asc_base:#x} RTKit {booted:?} v{} running={running} endpoints={eps:02x?}",
            kit.version());
        let irqs = asc_interrupts(asc_base);
        let rx_irq = mailbox_rx_line(&irqs)
            .filter(|&line| media::register_engine(Engine::Dcp, &[line], Some(super::super::apple_jit::svc_sleep_word())))
            .map(|line| RxIrq { line, seen: 0, drains: 0, armed: false, trust: IrqTrust::new(true, TimerClock.now_ns()) });
        let _ = writeln!(LogWriter, "[disp] hdmi: mailbox interrupts {irqs:#x?}, receive line {:#x?}", rx_irq.as_ref().map(|irq| irq.line));
        let hub = Hub {
            kit, fw: fw.clone(), svcs: Vec::new(), link_words: VecDeque::new(), phy, hpd, ports: Vec::new(), watch: PortWatch::default(),
            pending: Vec::new(), correlation: 0, reports: Vec::new(), fw_lines: 0, port_lines: 0, link_started: false, link_active: false,
            link_closed: false, ool_seen: false, in_retry: false, deadline_ns: None, fault: None, opened_port: None, opened_av: None, opened_channels: Vec::new(),
            drains: 0,
        };
        let mut iomfb = IomfbState::new(dcp_log);
        let relay_fw = fw.clone();
        let scan = Rc::new(RefCell::new(scan));
        let scan16 = Rc::new(RefCell::new(scan16));
        let relay_scan = scan.clone();
        let relay_scan16 = scan16.clone();
        let relay_l2 = [scan_l2_0, scan_l2_16];
        let mut d451_slot = 0u64;
        iomfb.set_relay_allocator(alloc::boxed::Box::new(move |_options, size, align| {
            let aligned_size = usize::try_from(size).ok()?.checked_next_multiple_of(align.max(1) as usize)?.min(D451_MAX_RELAY_BYTES);
            if aligned_size == 0 || usize::try_from(size).ok()? > D451_MAX_RELAY_BYTES {
                return None;
            }
            let low_iova = D451_RELAY_BASE + d451_slot * D451_RELAY_STRIDE;
            d451_slot += 1;
            let len_u64 = aligned_size.next_multiple_of(DART_PAGE_SIZE as usize) as u64;
            let b = AppleDma.alloc(len_u64 as usize, false).ok()?;
            let pa = b.bus();
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
            let (id, iova) = {
                let mut fw = relay_fw.borrow_mut();
                fw.buffers.push(b);
                let iova = if fw.dart.map(low_iova, pa, len_u64, IoProt::RW).is_ok() {
                    fw.ranges.push((low_iova, len_u64));
                    low_iova
                } else {
                    let fb = fw.dart.alloc_iova(len_u64)?;
                    fw.dart.map(fb, pa, len_u64, IoProt::RW).ok()?;
                    fw.ranges.push((fb, len_u64));
                    fb
                };
                fw.alloc_count += 1;
                (fw.buffers.len() as u64, iova)
            };
            let res0 = relay_scan.borrow_mut().map(iova, pa, len_u64, IoProt::RW);
            let res16 = relay_scan16.borrow_mut().as_mut().map(|s16| s16.map(iova, pa, len_u64, IoProt::RW));
            let _ = writeln!(LogWriter, "[disp] hdmi: D451 disp map iova={iova:#x} pa={pa:#x} len={len_u64:#x} r0={res0:?} r16={res16:?}");
            if res0.is_err() || matches!(res16, Some(Err(_))) {
                return None;
            }
            if let Err(e) = set_disp_pte_bit1(&relay_l2, dart_disp_regs, iova, len_u64) {
                let _ = writeln!(LogWriter, "[disp] hdmi relay: {e}");
                return None;
            }
            Some(RelayBuffer { iova, size: aligned_size as u64, id })
        }));
        DCP_QUIET.store(false, Ordering::Relaxed);
        let mut live = Self {
            hub: Rc::new(RefCell::new(hub)), asc, fw, scan, scan16, scan_l2: [scan_l2_0, scan_l2_16], dart_disp_regs, link: None, iomfb, swaps: SwapTracker::default(),
            free_frames: Vec::new(), swapchain_buffers: None, swapchain_enabled: false, tearing_down: false, flip_modes: None, export_seen: None, watch: PresentWatch::new(SWAP_OVERDUE_NS), flips_submitted: 0, flips_completed: 0,
            retained: Vec::new(), checks, phy_boot, handoff: None, rtkit_ok, iomfb_ok: false, stayed_off_gen: None, unusable_exports: None,
            scanout: ScanoutPhase::Idle, scanout_ready_ns: 0, status: "HDMI: DCP RTKit boot failed", displayed: false, output_width: 0, output_height: 0, attempts: 0, last_poll: 0, unrouted: IrqTrust::new(false, TimerClock.now_ns()),
            stepping: false, rx_irq, mode: None, change: None, change_result: None, mode_changes: 0, idle: Vec::new(), next_buffer: BOOT_SWAPCHAIN_BUFFERS, disp_slots: 0,
        };
        if rtkit_ok { live.bring_up(); }
        if !live.can_quiesce_cleanly() {
            let link_ok = live.link.as_ref().is_none_or(|l| l.is_ready() && !l.has_pending());
            let hub = live.hub.borrow();
            let broken_eps: Vec<_> = hub.svcs.iter().filter(|s| s.broken).map(|s| s.ep).collect();
            let dart_errs: Vec<_> = live.checks.iter().filter_map(|c| c.fault().map(|f| (c.name, f))).collect();
            let _ = writeln!(LogWriter, "[disp] hdmi: quiesce blocked rtkit={rtkit_ok} link={link_ok} hub={:?} broken={broken_eps:x?} dart={dart_errs:x?}", hub.fault);
        }
        let _ = writeln!(LogWriter, "[disp] hdmi: {}", live.status);
        Ok(live)
    }

    fn bring_up(&mut self) {
        {
            let mut hub = self.hub.borrow_mut();
            if !hub.start_endpoints() {
                self.status = "HDMI: AFK port services incomplete";
            }
            hub.open_services();
            hub.watch_port();
        }
        if let Err(e) = self.start_link() {
            let _ = writeln!(LogWriter, "[disp] hdmi: DCPLink {e}");
            self.status = "HDMI: DCPLink down";
            return;
        }
        self.start_iomfb();
    }

    fn start_link(&mut self) -> core::result::Result<(), String> {
        let iova = {
            let mut hub = self.hub.borrow_mut();
            hub.kit.start_endpoint(dcp::EP_DCPLINK).map_err(|e| format!("start {e:?}"))?;
            hub.link_started = true;
            hub.link_active = true;
            DartBuffers(self.fw.clone()).alloc_buffer(dcp::EP_DCPLINK, dcplink::SHARED_SIZE).map_err(|e| format!("buffer {e:?}"))?
        };
        let index = self.fw.borrow().buffers.len() - 1;
        let mut link = DcpLink::new(
            LinkIo { hub: self.hub.clone(), fw: self.fw.clone(), checks: self.checks.clone(), index, pump_deadline_ns: None },
            0,
            LINK_TIMEOUT_NS,
        );
        let info = link.start(iova);
        let _ = writeln!(LogWriter, "[disp] hdmi: DCPLink shared={iova:#x} {info:x?}");
        let up = info.is_ok();
        // Kept even when broken: the DCP may still own the buffer, which teardown must see.
        self.link = Some(link);
        if up { Ok(()) } else { Err(String::from("handshake failed")) }
    }

    fn call(&mut self, name: &str, s: dcplink::Selector, input: &[u8], out: usize) -> Option<Vec<u8>> {
        let link = self.link.as_mut().filter(|l| l.is_ready())?;
        let r = self.iomfb.call(link, s, input, out);
        let _ = writeln!(LogWriter, "[disp] hdmi: {s} {name} -> {:x?}", r.as_ref().map(|o| &o[..o.len().min(16)]));
        r.ok()
    }

    fn call_quiet(&mut self, name: &str, s: dcplink::Selector, input: &[u8], out: usize, verbose: bool) -> Option<Vec<u8>> {
        let link = self.link.as_mut().filter(|l| l.is_ready())?;
        let r = self.iomfb.call(link, s, input, out);
        if verbose || r.is_err() {
            let _ = writeln!(LogWriter, "[disp] hdmi: {s} {name} -> {:x?}", r.as_ref().map(|o| &o[..o.len().min(16)]));
        }
        r.ok()
    }

    fn call_guarded(&mut self, name: &str, s: dcplink::Selector, input: &[u8], out: usize) -> Option<Vec<u8>> {
        self.call_guarded_on_drained(name, s, input, out, |_| true)
    }

    fn call_guarded_terminal(&mut self, name: &str, s: dcplink::Selector, input: &[u8], out: usize) -> Option<Vec<u8>> {
        let link = self.link.as_mut().filter(|l| l.is_ready())?;
        let r = self.iomfb.call_guarded_terminal(link, s, input, out);
        let _ = writeln!(LogWriter, "[disp] hdmi: {s} {name} -> {:x?}", r.as_ref().map(|o| &o[..o.len().min(16)]));
        r.ok()
    }

    fn call_guarded_on_drained(
        &mut self,
        name: &str,
        s: dcplink::Selector,
        input: &[u8],
        out: usize,
        should_send: impl FnMut(&mut IomfbState) -> bool,
    ) -> Option<Vec<u8>> {
        let link = self.link.as_mut().filter(|l| l.is_ready())?;
        let r = self.iomfb.call_guarded_on_drained(link, s, input, out, should_send);
        let _ = writeln!(LogWriter, "[disp] hdmi: {s} {name} -> {:x?}", r.as_ref().map(|o| &o[..o.len().min(16)]));
        r.ok()
    }

    fn service(&mut self, ns: u64, done: impl FnMut(&IomfbState) -> bool) -> bool {
        let Some(link) = self.link.as_mut().filter(|l| l.is_ready()) else { return false };
        link.service_until(ns, &mut self.iomfb, done).unwrap_or(false)
    }

    /// §8.1: start, late init, power on, digital-out state; then the mode export (§8.2).
    fn start_iomfb(&mut self) {
        let started = self.call("start_signal", sel::START_SIGNAL, &[], 4);
        let start_ok = started.as_ref().is_some_and(|o| o.first() == Some(&1));
        // The off pair (`D576` and `D572`, both `(false, false)`) as `A401` completes.
        let start_gen = self.iomfb.active_generation;
        let off_at_start = start_ok
            && self.iomfb.power_state == Some((false, false))
            && self.iomfb.dart_power == Some((false, false))
            && self.iomfb.power_off_generation == Some(start_gen)
            && self.iomfb.dart_off_generation == Some(start_gen);
        let late = if start_ok { self.call("late_init_signal", sel::LATE_INIT_SIGNAL, &calls::late_init_signal_input(), 4) } else { None };
        let late_ok = late.as_ref().is_some_and(|o| o.first() == Some(&1));
        // ... and nothing signalled active during `A000` either.
        let pre_off = off_at_start && self.iomfb.active_generation == start_gen;
        // Baselines right before `A473(on)`: a power-on signalled after this means the pipe did
        // not stay off (§8.4).
        let (mut on_before_power, mut dart_on_before) = (self.iomfb.power_on_signals, self.iomfb.dart_on_signals);
        let mut gen_after_mark = None;
        let power = if late_ok {
            // Clear A401-era off indications before issuing A473(on).
            self.iomfb.mark_active();
            on_before_power = self.iomfb.power_on_signals;
            dart_on_before = self.iomfb.dart_on_signals;
            gen_after_mark = Some(self.iomfb.active_generation);
            self.call("set_power_state(on)", sel::SET_POWER_STATE, &calls::set_power_state_input(true), 8)
        } else {
            None
        };
        let power_ok = power.as_ref().is_some_and(|o| o.len() >= 8 && word(o, 4) == 0);
        if power_ok {
            self.iomfb_ok = true;
            let dout = self.call("get_digital_out_state", sel::GET_DIGITAL_OUT_STATE, &calls::get_digital_out_state_input(), 8);
            let dout_off = dout.as_ref().is_some_and(|o| o.len() >= 8 && word(o, 0) == 0 && word(o, 4) == 0);
            let exported = self.service(2_500 * MS, |s| s.timing_exports > 0 && s.color_exports > 0);
            let s = &self.iomfb;
            let stayed_off = gen_after_mark.filter(|&g| {
                pre_off
                    && dout_off
                    && s.active_generation == g
                    && s.power_on_signals == on_before_power
                    && s.dart_on_signals == dart_on_before
                    && s.timing_exports == 0
                    && s.color_exports == 0
                    && !s.mode_export_attempted
                    && !s.has_staged_property()
                    && s.power_state.is_none()
                    && s.dart_power.is_none()
                    && s.timings.is_empty()
            });
            self.stayed_off_gen = stayed_off;
            let _ = writeln!(LogWriter, "[disp] hdmi: iomfb started={start_ok} late={late_ok} power={:x?} dout_off={dout_off} exported={exported} stayed_off={stayed_off:?} pre_off={pre_off} off_at_start={off_at_start} gen=({start_gen},{},{:?},{:?},{:?},{:?}) timings={} colours={} hotplug={:x?} power_state={:?} hw_boot={:?}",
                power.map(|p| (word(&p, 0), word(&p, 4))), s.active_generation, gen_after_mark, s.power_off_generation, s.dart_off_generation, (s.power_on_signals, on_before_power, s.dart_on_signals, dart_on_before), s.timings.len(), s.colors.len(), s.hotplug, s.power_state, s.hw_boot);
            for t in s.timings.iter().take(48) { let _ = writeln!(LogWriter, "[disp] hdmi: timing {t:?}"); }
            for c in s.colors.iter().take(24) { let _ = writeln!(LogWriter, "[disp] hdmi: colour {c:?}"); }
            self.status = if s.timings.is_empty() { "HDMI: no timings exported" } else { "HDMI: timings exported, no swap yet" };
        } else {
            let _ = writeln!(LogWriter, "[disp] hdmi: IOMFB startup failed (start={start_ok} late={late_ok} power={power_ok})");
            self.status = "HDMI: IOMFB startup failed";
        }
        self.scanout_ready_ns = TimerClock.now_ns().wrapping_add(2_000 * MS);
    }

    /// The swap-submit record of the firmware build on the link (§10.4.1); None for a build
    /// whose record is not known.
    fn swap_layout(&self) -> Option<SwapLayout> {
        self.link.as_ref().and_then(|l| l.info().crc).and_then(SwapLayout::for_crc)
    }

    /// True while no mode export followed the one `modes` names and the session is clean.
    fn mode_still_current(&self, modes: u32) -> bool {
        self.can_quiesce_cleanly() && !self.iomfb.timings.is_empty() && self.iomfb.mode_generation == modes
    }

    fn take_scanout_frame(&mut self) -> Option<Frame> {
        match core::mem::replace(&mut self.scanout, ScanoutPhase::Idle) {
            ScanoutPhase::SwapBegin { frame, .. }
            | ScanoutPhase::SwapStart { frame, .. }
            | ScanoutPhase::SwapSubmit { frame, .. } => Some(frame),
            ScanoutPhase::BuildFrame { build, .. } => {
                Self::drop_build(build);
                None
            }
            other => {
                self.scanout = other;
                None
            }
        }
    }

    /// Frees a frame that never reached a DART.
    fn drop_build(build: FrameBuild) {
        if let Some(buf) = build.buf {
            AppleDma.free(buf);
        }
    }

    /// Advances non-blocking mode set -> post-mode settle -> frame allocation, drawing, copy and
    /// mapping -> `A403` -> `A406` -> `A408` -> `D590` completion across `poll()` ticks, each
    /// tick doing a bounded share; returns `true` while a phase remains active.
    fn step_scanout(&mut self) -> bool {
        let now = TimerClock.now_ns();
        let phase = core::mem::replace(&mut self.scanout, ScanoutPhase::Idle);
        match phase {
            ScanoutPhase::Idle => {
                if self.displayed || !self.iomfb_ok || self.iomfb.dart_faulted || self.iomfb.lifecycle_fault {
                    return false;
                }
                if self.checks.iter().any(|c| c.fault().is_some()) {
                    self.iomfb.dart_faulted = true;
                    return false;
                }
                // Parked buffers (a swap completed undisplayed or aborted) stay pinned until
                // teardown and never block a retry: swap IDs only grow, so none can alias them.
                if self.swaps.pending() > 0 || self.attempts >= 2 || self.iomfb.timings.is_empty() {
                    return false;
                }
                if now.wrapping_sub(self.scanout_ready_ns) >= (1u64 << 63) {
                    return true;
                }
                let exports = (self.iomfb.timing_exports, self.iomfb.color_exports);
                if self.unusable_exports == Some(exports) {
                    return false;
                }
                if self.swap_layout().is_none() {
                    // A wrong record stops the firmware: an unknown build gets no swap.
                    self.unusable_exports = Some(exports);
                    self.status = "HDMI: unknown DCP firmware build, no swap";
                    let _ = writeln!(LogWriter, "[disp] hdmi: {} (DCPLink {:x?})", self.status, self.link.as_ref().map(|l| l.info()));
                    return false;
                }
                let candidates = iomfb::ranked_modes(
                    &self.iomfb.timings,
                    &self.iomfb.timing_color_modes,
                    &self.iomfb.colors,
                );
                if candidates.is_empty() {
                    if self.unusable_exports != Some(exports) {
                        let _ = writeln!(LogWriter, "[disp] hdmi: no usable mode among the exported ones");
                    }
                    self.unusable_exports = Some(exports);
                    return false;
                }
                self.unusable_exports = None;
                self.stayed_off_gen = None;
                self.iomfb.mark_active();
                let modes = self.iomfb.mode_generation;
                let req = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                let prev_on = self.iomfb.power_on_signals;
                let out = self.call("set_power_state(on=1,0000)", sel::SET_POWER_STATE, &req, 8);
                let _ = writeln!(LogWriter, "[disp] hdmi: A473(1,0000) before mode out={out:x?} pwr_on={} (prev={prev_on}) pwr_state={:?} dart={:?}",
                    self.iomfb.power_on_signals, self.iomfb.power_state, self.iomfb.dart_power);
                let _ = self.call("set_display_device(2)", dcplink::Selector::new(b"A411"), &2u32.to_le_bytes(), 4);
                let mut chosen = None;
                for (color, timing) in candidates {
                    let _ = writeln!(LogWriter, "[disp] hdmi: try mode {timing:?} colour {color:?}");
                    let set = self.call("set_digital_out_mode", sel::SET_DIGITAL_OUT_MODE, &calls::set_digital_out_mode_input(color.id, timing.id), 4);
                    if set.as_ref().is_some_and(|o| word(o, 0) == 0) {
                        chosen = Some((color, timing));
                        break;
                    }
                    let _ = writeln!(
                        LogWriter,
                        "[disp] hdmi: A413 refused {}x{}@{}mHz (timing={} colour={}) -> stepping down",
                        timing.width, timing.height, timing.refresh_mhz, timing.id, color.id
                    );
                }
                let Some((color, timing)) = chosen else {
                    self.attempts += 1;
                    self.status = "HDMI: mode set refused";
                    let _ = writeln!(LogWriter, "[disp] hdmi: {}", self.status);
                    return false;
                };
                self.output_width = timing.width;
                self.output_height = timing.height;
                self.mode = Some((color, timing));
                self.scanout = ScanoutPhase::ProbePower { color, timing, modes };
                true
            }
            ScanoutPhase::ProbePower { color, timing, modes } => {
                if !self.mode_still_current(modes) {
                    return false;
                }
                let _ = self.call("get_digital_out_state(after mode)", sel::GET_DIGITAL_OUT_STATE, &calls::get_digital_out_state_input(), 8);
                self.scanout = ScanoutPhase::WaitPostMode { deadline_ns: TimerClock.now_ns().wrapping_add(300 * MS), color, timing, modes };
                true
            }
            ScanoutPhase::WaitPostMode { deadline_ns, color, timing, modes } => {
                if !self.mode_still_current(modes) {
                    if self.checks.iter().any(|c| c.fault().is_some()) {
                        self.iomfb.dart_faulted = true;
                    }
                    let _ = writeln!(LogWriter, "[disp] hdmi: mode settle invalidated before frame setup");
                    return false;
                }
                if now.wrapping_sub(deadline_ns) >= (1u64 << 63) {
                    self.scanout = ScanoutPhase::WaitPostMode { deadline_ns, color, timing, modes };
                    return true;
                }
                self.scanout = ScanoutPhase::AllocMapFrame { color, timing, modes };
                true
            }
            ScanoutPhase::AllocMapFrame { color, timing, modes } => {
                if !self.mode_still_current(modes) {
                    if self.checks.iter().any(|c| c.fault().is_some()) {
                        self.iomfb.dart_faulted = true;
                    }
                    let _ = writeln!(LogWriter, "[disp] hdmi: mode superseded before frame allocation");
                    return false;
                }
                if !self.swaps.try_reserve() || self.retained.try_reserve(1).is_err() {
                    return self.frame_failed("HDMI: swap bookkeeping out of memory");
                }
                let Some(surface) = SurfaceContents::try_linear(SURFACE_ID, timing.width, timing.height, iomfb::FOURCC_BGRA) else {
                    return self.frame_failed("HDMI: invalid surface dimensions");
                };
                let _ = writeln!(LogWriter, "[disp] hdmi: mode {}x{} {}.{:03} Hz timing={} colour={} ({}-bit)",
                    timing.width, timing.height, timing.refresh_mhz / 1000, timing.refresh_mhz % 1000,
                    timing.id, color.id, color.depth);
                match Self::draw_frame(&surface, "Starting MakepadOS") {
                    Ok(build) => {
                        self.scanout = ScanoutPhase::BuildFrame { build, modes };
                        true
                    }
                    Err(e) => self.frame_failed(e),
                }
            }
            ScanoutPhase::BuildFrame { mut build, modes } => {
                if !self.mode_still_current(modes) {
                    Self::drop_build(build);
                    let _ = writeln!(LogWriter, "[disp] hdmi: mode superseded while building the frame");
                    return false;
                }
                let bytes = build.pixels.len() * 4;
                let Some(buf) = build.buf.as_ref() else {
                    let len = u64::from(build.stride) * u64::from(build.height);
                    match AppleDma.alloc(len.next_multiple_of(DART_PAGE_SIZE) as usize, false) {
                        Ok(buf) => build.buf = Some(buf),
                        Err(_) => return self.frame_failed("HDMI: framebuffer allocation failed"),
                    }
                    self.scanout = ScanoutPhase::BuildFrame { build, modes };
                    return true;
                };
                if build.copied < bytes {
                    let end = (build.copied + FRAME_COPY_BYTES).min(bytes);
                    build.chunk.clear();
                    for p in &build.pixels[build.copied / 4..end / 4] {
                        build.chunk.extend_from_slice(&p.to_le_bytes());
                    }
                    buf.write(build.copied, &build.chunk);
                    build.copied = end;
                    self.scanout = ScanoutPhase::BuildFrame { build, modes };
                    return true;
                }
                let frame = match self.map_frame(build) {
                    Ok(f) => f,
                    Err(e) => return self.frame_failed(e),
                };
                let _ = writeln!(LogWriter, "[disp] hdmi: framebuffer {}x{} stride={} pa={:#x} bytes={:#x} disp_iova={:#x} dcp_iova={:#x}",
                    frame.width, frame.height, frame.stride, frame.buf.bus(), frame.len, frame.disp_iova, frame.dcp_iova);
                self.scanout = ScanoutPhase::SwapBegin { frame, modes };
                true
            }
            ScanoutPhase::SwapBegin { frame, modes } => {
                if !self.mode_still_current(modes) {
                    self.retire(frame);
                    let _ = writeln!(LogWriter, "[disp] hdmi: mode superseded before swap_begin");
                    return false;
                }
                if self.call("swap_begin", sel::SWAP_BEGIN, &[], 0).is_none() {
                    self.attempts += 1;
                    self.retire(frame);
                    self.status = "HDMI: swap_begin failed";
                    let _ = writeln!(LogWriter, "[disp] hdmi: {}", self.status);
                    return false;
                }
                let _ = self.call("get_config_frame_size", sel::GET_CONFIG_FRAME_SIZE, &calls::get_config_frame_size_input(), 8)
                    .map(|o| { let _ = writeln!(LogWriter, "[disp] hdmi: A103 config_frame={:?}", calls::size_output(&o)); });
                self.scanout = ScanoutPhase::SwapStart { frame, modes };
                true
            }
            ScanoutPhase::SwapStart { frame, modes } => {
                if !self.mode_still_current(modes) {
                    self.retire(frame);
                    let _ = writeln!(LogWriter, "[disp] hdmi: mode superseded before swap_start");
                    return false;
                }
                let start_out = self.call("swap_start", sel::SWAP_START, &calls::swap_start_input(), 8).map(|o| calls::pair_output(&o));
                let Some((swap_id, start_status)) = start_out.filter(|&(id, st)| id != 0 && st == 0) else {
                    self.attempts += 1;
                    let _ = writeln!(LogWriter, "[disp] hdmi: swap_start rejected {start_out:x?}");
                    self.retire(frame);
                    self.status = "HDMI: swap_start failed";
                    return false;
                };
                if !self.swaps.can_submit(swap_id) {
                    self.attempts += 1;
                    self.retire(frame);
                    self.status = "HDMI: stale swap_id rejected";
                    let _ = writeln!(LogWriter, "[disp] hdmi: swap_start id {swap_id} not newer than the last swap");
                    return false;
                }
                self.scanout = ScanoutPhase::SwapSubmit { frame, swap_id, start_status, modes };
                true
            }
            ScanoutPhase::SwapSubmit { frame, swap_id, start_status, modes } => {
                if !self.mode_still_current(modes) {
                    self.retire(frame);
                    let _ = writeln!(LogWriter, "[disp] hdmi: mode superseded before swap_submit_main");
                    return false;
                }
                let (w, h) = (frame.width, frame.height);
                let Some(surface) = SurfaceContents::try_linear(SURFACE_ID, w, h, iomfb::FOURCC_BGRA) else {
                    self.attempts += 1;
                    self.retire(frame);
                    self.status = "HDMI: invalid surface dimensions";
                    return false;
                };
                if !self.swaps.try_reserve() || self.retained.try_reserve(1).is_err() {
                    self.attempts += 1;
                    self.retire(frame);
                    self.status = "HDMI: swap bookkeeping out of memory";
                    let _ = writeln!(LogWriter, "[disp] hdmi: {}", self.status);
                    return false;
                }
                // Display-only (t8132): `dart-disp` maps the layer, `completed = 1`, no DCP
                // mapping. Timestamps are 24 MHz ticks, 100 ms ahead.
                let dst_w = if self.output_width != 0 { self.output_width } else { w };
        let dst_h = if self.output_height != 0 { self.output_height } else { h };
        let mut rec = SwapRec::scaled(swap_id, surface.surface_id, w, h, dst_w, dst_h);
                rec.completed = 1;
                rec.map_dcp = false;
                let freq = crate::arch::arm64::timer::freq_hz().max(1);
                let ts = ((u128::from(crate::arch::arm64::timer::counter()) * 24_000_000 / u128::from(freq)) as u64).wrapping_add(100 * 24_000);
                let input = self.swap_layout().and_then(|layout| {
                    let input = iomfb::try_swap_submit_input(layout, &rec, &[Some(surface), None, None, None], [frame.disp_iova, 0, 0, 0], [0u64; 4], [0, 0, 1, 1, 1, 0, 1, 0], ts)?;
                    Some((layout, input))
                });
                let Some((layout, input)) = input else {
                    self.attempts += 1;
                    self.retire(frame);
                    self.status = "HDMI: swap_submit out of memory";
                    let _ = writeln!(LogWriter, "[disp] hdmi: {}", self.status);
                    return false;
                };
                let _ = writeln!(LogWriter, "[disp] hdmi: swap {swap_id} {} in={:#x} out={:#x}", layout.selector, input.len(), iomfb::SWAP_SUBMIT_OUT_LEN);
                let mut posted = false;
                let submit_res = match self.link.as_mut().filter(|l| l.is_ready()) {
                    Some(link) => Some(self.iomfb.call_swap_submit_sel(link, layout.selector, swap_id, modes, &input, iomfb::SWAP_SUBMIT_OUT_LEN, &mut posted)),
                    None => None,
                };
                self.stayed_off_gen = None;
                self.attempts += 1;
                let (ok, w1, submit_status) = match submit_res {
                    Some(Ok(o)) => calls::swap_submit_output(&o),
                    Some(Err(e)) => {
                        let _ = writeln!(LogWriter, "[disp] hdmi: swap {swap_id} {} swap_submit -> Err({e:?}) posted={posted}", layout.selector);
                        if posted {
                            // The DCP may own the frame: it stays tracked until teardown.
                            if let Err(rejected) = self.swaps.submit(swap_id, frame) {
                                self.retain_pinned(rejected);
                            }
                            self.status = "HDMI: swap_submit_main failed";
                        } else {
                            self.absorb_swaps();
                            self.retire(frame);
                            self.status = "HDMI: DCPLink drain failed before A408";
                        }
                        return false;
                    }
                    None => {
                        self.retire(frame);
                        self.status = "HDMI: DCPLink unavailable before A408";
                        return false;
                    }
                };
                let _ = writeln!(LogWriter, "[disp] hdmi: swap {swap_id} start_status={start_status:#x} ts={ts} submit ok={ok} w1={w1:#x} status={submit_status:#x}");
                if let Err(rejected) = self.swaps.submit(swap_id, frame) {
                    self.retain_pinned(rejected);
                    self.status = "HDMI: duplicate swap_id rejected";
                    return false;
                }
                if submit_status == 0 {
                    self.scanout = ScanoutPhase::WaitComplete { deadline_ns: TimerClock.now_ns().wrapping_add(1_500 * MS) };
                    true
                } else {
                    // Refused: no `D590` follows, so the frame is parked until teardown.
                    self.swaps.abort(swap_id);
                    self.absorb_swaps();
                    self.status = "HDMI: swap_submit_main rejected";
                    let _ = writeln!(LogWriter, "[disp] hdmi: {}", self.status);
                    false
                }
            }
            ScanoutPhase::WaitComplete { deadline_ns } => {
                if self.displayed || self.swaps.pending() == 0 {
                    self.status = if self.displayed {
                        "HDMI scanout live (D590 displayed)"
                    } else {
                        "HDMI: swap submitted, not displayed"
                    };
                    let _ = writeln!(LogWriter, "[disp] hdmi: {}", self.status);
                    return false;
                }
                if now.wrapping_sub(deadline_ns) < (1u64 << 63) {
                    self.status = "HDMI: swap submitted, not displayed";
                    let _ = writeln!(LogWriter, "[disp] hdmi: {}", self.status);
                    return false;
                }
                self.scanout = ScanoutPhase::WaitComplete { deadline_ns };
                true
            }
        }
    }

    /// Counts a failed frame attempt; always false (no phase follows).
    fn frame_failed(&mut self, status: &'static str) -> bool {
        self.attempts += 1;
        self.status = status;
        let _ = writeln!(LogWriter, "[disp] hdmi: {status}");
        false
    }

    /// Draws the centered native-resolution MakepadOS dark boot splash into a staging copy of
    /// `surface`; the DMA buffer comes next tick.
    fn draw_frame(surface: &SurfaceContents, status: &str) -> core::result::Result<FrameBuild, &'static str> {
        let (width, height, stride) = (surface.width, surface.height, surface.stride);
        let count = (stride as usize / 4).checked_mul(height as usize).ok_or("HDMI: surface size overflow")?;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(count).map_err(|_| "HDMI: framebuffer staging out of memory")?;
        pixels.resize(count, 0);
        let mut chunk = Vec::new();
        chunk.try_reserve_exact(FRAME_COPY_BYTES).map_err(|_| "HDMI: framebuffer staging out of memory")?;
        let info = FramebufferInfo {
            present: 1, format: PixelFormat::Bgrx8888 as u32, phys_base: 0, size: 0, width, height, stride_pixels: stride / 4, bpp: 32,
        };
        if !boot_splash::draw_sky(&mut pixels, &info) {
            return Err("HDMI: boot splash refused the surface");
        }
        boot_splash::update_bar(&mut pixels, &info, 0, status, false);
        Ok(FrameBuild { pixels, chunk, buf: None, copied: 0, width, height, stride })
    }

    /// Maps a DMA framebuffer at `disp_iova` in `dart-disp` (SIDs 0 & 16, bit 1 set) and in
    /// `dart-dcp` (§5.1). On failure the buffer is retained until teardown.
    fn map_dma_frame(
        &mut self,
        buf: AppleDmaBuf,
        slot: usize,
        surface_id: u32,
        disp_iova: u64,
        width: u32,
        height: u32,
        stride: u32,
    ) -> core::result::Result<Frame, &'static str> {
        let len = (u64::from(stride) * u64::from(height)).next_multiple_of(DART_PAGE_SIZE);
        let pa = buf.bus();
        if let Some(i) = DISP_SLOTS.iter().position(|&(at, _)| at == disp_iova) {
            self.disp_slots |= 1 << i;
        }
        let disp = self.scan.borrow_mut().map(disp_iova, pa, len, IoProt::RW).ok().map(|()| disp_iova);
        let disp16 = disp.and_then(|iova| {
            self.scan16.borrow_mut().as_mut().map_or(Some(()), |s16| s16.map(iova, pa, len, IoProt::RW).ok())
        });
        let dcp = disp16.and_then(|()| {
            if let Err(e) = set_disp_pte_bit1(&self.scan_l2, self.dart_disp_regs, disp_iova, len) {
                let _ = writeln!(LogWriter, "[disp] hdmi frame: {e}");
                return None;
            }
            let mut fw = self.fw.borrow_mut();
            let iova = fw.dart.alloc_iova(len)?;
            fw.dart.map(iova, pa, len, IoProt::RW).ok().map(|()| iova)
        });
        match (disp, dcp) {
            (Some(disp_iova), Some(dcp_iova)) => Ok(Frame {
                buf, len, disp_iova, dcp_iova, width, height, stride, slot, surface_id, id: slot as u32,
            }),
            _ => {
                if self.retained.try_reserve(1).is_ok() {
                    self.retained.push(buf);
                } else {
                    core::mem::forget(buf);
                }
                Err("HDMI: framebuffer DART mapping failed")
            }
        }
    }

    /// Maps a filled initial frame in `dart-disp` and `dart-dcp` (§5.1).
    fn map_frame(&mut self, build: FrameBuild) -> core::result::Result<Frame, &'static str> {
        let FrameBuild { buf, width, height, stride, .. } = build;
        let buf = buf.ok_or("HDMI: framebuffer missing")?;
        self.map_dma_frame(buf, 0, SWAPCHAIN_SURFACE_IDS[0], SWAPCHAIN_DISP_IOVAS[0], width, height, stride)
    }

    /// Initializes the persistent 2-buffer HDMI swapchain (`[slot0, slot1]`) once the first
    /// `D590` confirmed scanout is live: the frame on screen, of the monitor's mode, and a
    /// second of its size (`SWAPCHAIN_DISP_IOVAS`), shown 1:1.
    pub(super) fn init_swapchain(&mut self) -> Option<[HdmiScanoutHandoff; 2]> {
        if let Some(pair) = self.swapchain_buffers {
            return Some(pair);
        }
        if !self.displayed || self.tearing_down || self.swaps.pending() != 0 || !self.can_quiesce_cleanly() {
            return None;
        }
        let on_screen = self.swaps.on_screen()?;
        let slot0 = on_screen.handoff();
        let (width, height, stride) = (on_screen.width, on_screen.height, on_screen.stride);
        let len = (u64::from(stride) * u64::from(height)).next_multiple_of(DART_PAGE_SIZE);
        // Ensure slot 1 does not overlap D451 relay buffers (`D451_RELAY_BASE`).
        if SWAPCHAIN_DISP_IOVAS[1].checked_add(len).is_none_or(|end| end > D451_RELAY_BASE) {
            return None;
        }
        let Ok(buf1) = AppleDma.alloc(len as usize, false) else {
            let _ = writeln!(LogWriter, "[disp] hdmi: swapchain slot 1 DMA alloc failed");
            return None;
        };
        let frame1 = match self.map_dma_frame(buf1, 1, SWAPCHAIN_SURFACE_IDS[1], SWAPCHAIN_DISP_IOVAS[1], width, height, stride) {
            Ok(f) => f,
            Err(e) => {
                let _ = writeln!(LogWriter, "[disp] hdmi: swapchain slot 1 map failed: {e}");
                return None;
            }
        };
        let slot1 = frame1.handoff();
        let _ = writeln!(
            LogWriter,
            "[disp] hdmi: swapchain ready slot0={:#x} (pa={:#x}) slot1={:#x} (pa={:#x}) {}x{} stride={}",
            slot0.disp_iova, slot0.phys_addr, slot1.disp_iova, slot1.phys_addr, width, height, stride
        );
        self.free_frames.push(frame1);
        self.swapchain_buffers = Some([slot0, slot1]);
        self.swapchain_enabled = true;
        self.flip_modes = Some(self.iomfb.mode_generation);
        Some([slot0, slot1])
    }

    /// Extend the swapchain before handing the render targets to AGX.
    /// Every surface can be the last frame of an animation, including a cursor move.
    pub(super) fn add_backbuffer(&mut self, slot: usize, pa_limit: u64) -> Option<HdmiScanoutHandoff> {
        let [first, _] = self.swapchain_buffers?;
        let extra = slot.checked_sub(2)?;
        let iova = *EXTRA_SCANOUT_IOVAS.get(extra)?;
        let len = (u64::from(first.stride) * u64::from(first.height)).next_multiple_of(DART_PAGE_SIZE);
        if self.tearing_down || !self.swapchain_enabled || self.free_frames.iter().any(|f| f.slot == slot)
            || len > EXTRA_SCANOUT_IOVAS[1] - EXTRA_SCANOUT_IOVAS[0] || iova.checked_add(len)? > D451_RELAY_BASE
        {
            return None;
        }
        self.free_frames.try_reserve(1).ok()?;
        let buf = AppleDma.alloc(len as usize, false).ok()?;
        if buf.bus().checked_add(len).is_none_or(|end| end > pa_limit) {
            AppleDma.free(buf);
            return None;
        }
        let id = EXTRA_SURFACE_IDS[extra];
        let frame = self.map_dma_frame(buf, slot, id, iova, first.width, first.height, first.stride).ok()?;
        let handoff = frame.handoff();
        self.free_frames.push(frame);
        Some(handoff)
    }

    fn mode_index(&self, modes: &[iomfb::EnumeratedAppleMode]) -> u32 {
        let at = self.mode.and_then(|(_, t)| {
            modes.iter().position(|m| (m.width, m.height, m.refresh_mhz) == (t.width, t.height, t.refresh_mhz))
        });
        at.map_or(APPLE_DISPLAY_NO_MODE, |i| i as u32)
    }

    /// The monitor's identity and modes as an `MKPADM01` record, once the swapchain runs.
    pub(super) fn display_modes(&self, handoff_crc: u32, set_mode_delta: i32) -> Option<Vec<u8>> {
        self.mode?;
        let [first, _] = self.swapchain_buffers?;
        let modes = self.iomfb.enumerated_modes();
        let entries: Vec<_> = modes.iter().map(|m| AppleDisplayModeEntry {
            timing_id: m.timing_id,
            color_id: m.color_id,
            width: m.width,
            height: m.height,
            refresh_mhz: m.refresh_mhz,
            flags: if m.preferred { APPLE_MODE_PREFERRED } else { 0 },
        }).collect();
        let identity = self.iomfb.identity.as_ref();
        let mut catalog = AppleDisplayCatalog {
            generation: self.mode_changes,
            active_index: self.mode_index(&modes),
            native_index: modes.iter().position(|m| m.preferred).map_or(APPLE_DISPLAY_NO_MODE, |i| i as u32),
            output_width: self.output_width,
            output_height: self.output_height,
            render_width: first.width,
            render_height: first.height,
            width_mm: identity.map_or(0, |i| u32::from(i.width_mm)),
            height_mm: identity.map_or(0, |i| u32::from(i.height_mm)),
            hdmi_set_mode_delta: set_mode_delta,
            fingerprint: iomfb::display_fingerprint(identity, &modes),
            flags: if identity.is_some_and(|i| i.raw_edid_fingerprint.is_some()) { APPLE_DISPLAY_HAS_EDID } else { 0 },
            handoff_crc,
            ..AppleDisplayCatalog::default()
        };
        catalog.set_name(identity.map_or("", |i| i.product_name.as_str()));
        let mut out = alloc::vec![0u8; AppleDisplayCatalog::encoded_len(entries.len())];
        catalog.encode(&entries, &mut out).ok()?;
        Some(out)
    }

    /// The display as a settled mode request leaves it; the caller adds a new swapchain.
    pub(super) fn applied_mode(&self) -> AppleAppliedMode {
        AppleAppliedMode {
            generation: self.mode_changes,
            active_index: self.mode_index(&self.iomfb.enumerated_modes()),
            output_width: self.output_width,
            output_height: self.output_height,
            refresh_mhz: self.mode.map_or(0, |(_, t)| t.refresh_mhz),
            ..AppleAppliedMode::default()
        }
    }

    /// The live swapchain by slot.
    pub(super) fn swapchain(&self) -> Vec<HdmiSwapchainBuffer> {
        let Some([first, _]) = self.swapchain_buffers else { return Vec::new() };
        let mut out: Vec<_> = self.swaps.on_screen().into_iter().chain(&self.free_frames)
            .filter(|f| (f.width, f.height) == (first.width, first.height))
            .map(|f| HdmiSwapchainBuffer { slot: f.slot, id: f.id, fb: f.handoff() })
            .collect();
        out.sort_by_key(|b| b.slot);
        out
    }

    pub(super) fn take_mode_result(&mut self) -> Option<HdmiModeResult> {
        self.change_result.take()
    }

    /// Starts a runtime change to the exported mode `(timing_id, color_id)` and returns an
    /// `APPLE_SET_MODE_*` code; a pending change ends in [`Self::take_mode_result`].
    ///
    /// A mode of the swapchain's frame size, or of half of it (the DCP scales the frames
    /// down), keeps every buffer. Any other gets a swapchain of its own size at free
    /// `dart-disp` addresses while the live one stays ready for the undo.
    pub(super) fn request_mode(&mut self, timing_id: u32, color_id: u32, limits: HdmiBufferLimits) -> i32 {
        if self.change.is_some() {
            return APPLE_SET_MODE_ERR_BUSY;
        }
        let (Some(previous), Some([first, _])) = (self.mode, self.swapchain_buffers) else {
            return APPLE_SET_MODE_ERR_UNAVAILABLE;
        };
        // The target comes from the current export, even one that no longer lists `previous`.
        if !self.swapchain_enabled || self.tearing_down || self.iomfb.has_staged_property() || self.iomfb.timings.is_empty() || !self.can_quiesce_cleanly() {
            return APPLE_SET_MODE_ERR_UNAVAILABLE;
        }
        let target = iomfb::ranked_modes(&self.iomfb.timings, &self.iomfb.timing_color_modes, &self.iomfb.colors)
            .into_iter()
            .find(|(c, t)| t.id == timing_id && c.id == color_id);
        let Some(target) = target else { return APPLE_SET_MODE_ERR_UNKNOWN_MODE };
        if (target.0.id, target.1.id) == (previous.0.id, previous.1.id) {
            return APPLE_SET_MODE_DONE;
        }
        let (width, height) = (target.1.width, target.1.height);
        let keeps = [(width, height), (width.saturating_mul(2), height.saturating_mul(2))].contains(&(first.width, first.height));
        let mut next = Vec::new();
        if keeps {
            // A frame the DCP never shows stays with it: after a failed change the renderer
            // still needs one to draw while another is on screen.
            if self.free_frames.len() + self.swaps.pending() < 2 {
                return APPLE_SET_MODE_ERR_UNAVAILABLE;
            }
        } else {
            for slot in 0..2 {
                let Some(frame) = self.map_chain_buffer(slot, width, height, limits) else {
                    for frame in next {
                        self.park(frame);
                    }
                    let _ = writeln!(LogWriter, "[disp] hdmi: no swapchain for {width}x{height}");
                    return APPLE_SET_MODE_ERR_NO_MEMORY;
                };
                next.push(frame);
            }
        }
        let ids = |(c, t): (iomfb::ColorMode, iomfb::Timing)| iomfb::ModeIds { color_id: c.id, timing_id: t.id };
        let now = TimerClock.now_ns();
        DCP_QUIET.store(false, Ordering::Relaxed);
        let _ = writeln!(
            LogWriter,
            "[disp] hdmi: mode change {}x{}@{}mHz -> {width}x{height}@{}mHz (timing={timing_id} colour={color_id}, {})",
            previous.1.width, previous.1.height, previous.1.refresh_mhz, target.1.refresh_mhz,
            if keeps { "same swapchain" } else { "new swapchain" }
        );
        // A frame scaled to another output size is no frame of the previous mode either.
        let resized = !keeps || (width, height) != (previous.1.width, previous.1.height);
        self.change = Some(ModeChange {
            seq: iomfb::ModeSwitch::new(ids(previous), ids(target), resized, MODE_SETTLE_NS, MODE_FRAME_NS),
            previous,
            target,
            own_swapchain: !keeps,
            next,
            limits,
            last_swap: None,
            withdrawn: false,
            drain_until: now.wrapping_add(MODE_FRAME_NS),
            give_up: now.wrapping_add(8 * MODE_FRAME_NS),
        });
        APPLE_SET_MODE_PENDING
    }

    /// Maps one buffer for a swapchain of `width x height` frames at a free `dart-disp`
    /// address: an idle buffer of that size, else new memory within `limits`.
    fn map_chain_buffer(&mut self, slot: usize, width: u32, height: u32, limits: HdmiBufferLimits) -> Option<Frame> {
        let stride = width.checked_mul(4)?;
        let len = (u64::from(stride) * u64::from(height)).next_multiple_of(DART_PAGE_SIZE);
        if len == 0 || len > DISP_SLOT_BYTES {
            return None;
        }
        let (iova, surface_id) = (0..DISP_SLOTS.len()).find(|i| self.disp_slots & (1 << i) == 0).map(|i| DISP_SLOTS[i])?;
        self.idle.try_reserve(1).ok()?;
        let (buf, id) = match self.idle.iter().position(|b| (b.width, b.height) == (width, height)) {
            Some(i) => {
                let idle = self.idle.swap_remove(i);
                (idle.buf, idle.id)
            }
            None => {
                if self.next_buffer >= limits.ids {
                    return None;
                }
                let buf = AppleDma.alloc(len as usize, false).ok()?;
                if buf.bus().checked_add(len).is_none_or(|end| end > limits.pa_limit) {
                    AppleDma.free(buf);
                    return None;
                }
                self.next_buffer += 1;
                (buf, self.next_buffer - 1)
            }
        };
        let mut frame = self.map_dma_frame(buf, slot, surface_id, iova, width, height, stride).ok()?;
        frame.id = id;
        Some(frame)
    }

    /// Takes a frame the DCP no longer reads out of both DARTs and keeps its memory idle.
    fn park(&mut self, f: Frame) {
        let (id, width, height) = (f.id, f.width, f.height);
        if let Some(buf) = self.unmap_frame(f) {
            self.idle.push(IdleBuffer { buf, id, width, height });
        }
    }

    /// Files a frame the DCP does not hold: with the live swapchain, with the one a mode
    /// change prepares, or idle.
    fn shelve(&mut self, f: Frame) {
        let size = (f.width, f.height);
        if self.swapchain_buffers.is_none_or(|[first, _]| (first.width, first.height) == size) {
            self.free_frames.push(f);
        } else if let Some(change) = self.change.as_mut().filter(|c| c.own_swapchain && (c.target.1.width, c.target.1.height) == size) {
            change.next.push(f);
        } else {
            self.park(f);
        }
    }

    /// Copies `from`'s pixels into `to`, or clears `to`.
    fn fill_frame(to: &Frame, from: Option<&Frame>) {
        let mut chunk = Vec::new();
        if chunk.try_reserve_exact(FRAME_COPY_BYTES).is_err() {
            return;
        }
        chunk.resize(FRAME_COPY_BYTES, 0u8);
        let mut off = 0;
        while off < to.len as usize {
            let n = (to.len as usize - off).min(chunk.len());
            if let Some(from) = from {
                from.buf.read(off, &mut chunk[..n]);
            }
            to.buf.write(off, &chunk[..n]);
            off += n;
        }
    }

    /// Advances a runtime mode change by one bounded step. The renderer's queued frames are
    /// shown first; once it holds no buffer the sequencer's calls run one per tick.
    fn step_mode_change(&mut self, exchange: &iomfb::ScanoutExchange<4>) -> core::result::Result<bool, &'static str> {
        use iomfb::{ModeSwitchCause, ModeSwitchResult, ModeSwitchStep};
        let now = TimerClock.now_ns();
        let reached = |at: u64| now.wrapping_sub(at) < 1 << 63;
        let pending = self.swaps.pending();
        let ready = self.swapchain_enabled && !self.tearing_down && self.poll_kexec_ready();
        let Some(change) = self.change.as_mut() else { return Ok(false) };
        if !ready {
            if reached(change.give_up) {
                self.end_mode_change(ModeSwitchResult::Lost(ModeSwitchCause::NoSignal));
            }
            return Ok(false);
        }
        if !change.withdrawn {
            if !exchange.withdraw() {
                if reached(change.drain_until) {
                    self.end_mode_change(ModeSwitchResult::RolledBack(ModeSwitchCause::Busy));
                    return Ok(false);
                }
                return self.present_queued(exchange);
            }
            change.withdrawn = true;
        }
        match change.seq.step(now, pending) {
            ModeSwitchStep::Wait => {}
            ModeSwitchStep::SetMode(ids) => {
                let set = self.call("set_digital_out_mode", sel::SET_DIGITAL_OUT_MODE, &calls::set_digital_out_mode_input(ids.color_id, ids.timing_id), 4);
                let accepted = set.as_ref().is_some_and(|o| word(o, 0) == 0);
                if accepted {
                    let _ = self.call("get_digital_out_state(after mode)", sel::GET_DIGITAL_OUT_STATE, &calls::get_digital_out_state_input(), 8);
                }
                if let Some(change) = self.change.as_mut() {
                    change.seq.mode_set(accepted, TimerClock.now_ns());
                }
            }
            ModeSwitchStep::PostFrame { target } => {
                let swap = self.post_mode_frame(target);
                if let Some(change) = self.change.as_mut() {
                    change.last_swap = swap.or(change.last_swap);
                    change.seq.frame_posted(swap, TimerClock.now_ns());
                }
            }
            ModeSwitchStep::Done(result) => self.end_mode_change(result),
        }
        Ok(false)
    }

    /// Posts the frame a mode change asks for, of the target swapchain or of the previous one
    /// for the undo, scaled to that mode. `None` when no frame could be posted.
    fn post_mode_frame(&mut self, target: bool) -> Option<u32> {
        let change = self.change.as_mut()?;
        let timing = if target { change.target.1 } else { change.previous.1 };
        let fresh = target && change.own_swapchain;
        let frame = if fresh { (!change.next.is_empty()).then(|| change.next.remove(0)) } else { self.free_frames.pop() }?;
        if !self.swaps.try_reserve() || self.retained.try_reserve(1).is_err() {
            self.shelve(frame);
            return None;
        }
        // Nothing renders during a mode change: the frame repeats what is on screen, or is
        // black on a swapchain of another size.
        match self.swaps.on_screen().filter(|on| on.len == frame.len && (on.width, on.height) == (frame.width, frame.height)) {
            Some(on) => Self::fill_frame(&frame, Some(on)),
            None if fresh => Self::fill_frame(&frame, None),
            None => {}
        }
        match self.submit_frame(frame, (timing.width, timing.height), self.iomfb.mode_generation) {
            Ok(swap) => Some(swap),
            Err((frame, e)) => {
                let _ = writeln!(LogWriter, "[disp] hdmi: mode change frame not posted: {e}");
                if let Some(frame) = frame {
                    self.shelve(frame);
                }
                None
            }
        }
    }

    /// The target mode is on screen: its swapchain becomes the live one.
    fn commit_mode(&mut self, change: &mut ModeChange) {
        let (_, timing) = change.target;
        if change.own_swapchain {
            // The previous size left the screen with the target's `D590`.
            for frame in core::mem::take(&mut self.free_frames) {
                self.park(frame);
            }
            self.free_frames = core::mem::take(&mut change.next);
            let pair = self.swaps.on_screen().map(Frame::handoff).zip(self.free_frames.first().map(Frame::handoff));
            if let Some((shown, spare)) = pair {
                self.swapchain_buffers = Some([shown, spare]);
            }
            for slot in 2..BOOT_SWAPCHAIN_BUFFERS as usize {
                let Some(frame) = self.map_chain_buffer(slot, timing.width, timing.height, change.limits) else { break };
                self.free_frames.push(frame);
            }
        }
        self.mode = Some(change.target);
        (self.output_width, self.output_height) = (timing.width, timing.height);
        self.mode_changes = self.mode_changes.wrapping_add(1);
    }

    fn end_mode_change(&mut self, result: iomfb::ModeSwitchResult) {
        use iomfb::{ModeSwitchCause as Cause, ModeSwitchResult as Outcome};
        let Some(mut change) = self.change.take() else { return };
        let mut new_swapchain = false;
        let code = match result {
            Outcome::Applied => {
                new_swapchain = change.own_swapchain;
                self.commit_mode(&mut change);
                APPLE_SET_MODE_DONE
            }
            Outcome::RolledBack(Cause::Busy) => APPLE_SET_MODE_ERR_BUSY,
            Outcome::RolledBack(Cause::Refused) => APPLE_SET_MODE_ERR_REFUSED,
            Outcome::RolledBack(Cause::NoSignal) => APPLE_SET_MODE_ERR_NO_SIGNAL,
            Outcome::Lost(_) => {
                // A swap the DCP never answered keeps its buffer; later frames go on without it.
                for swap in change.seq.stale_swap().into_iter().chain(change.last_swap) {
                    self.swaps.abort(swap);
                }
                APPLE_SET_MODE_ERR_ROLLBACK_FAILED
            }
        };
        for frame in core::mem::take(&mut change.next) {
            self.park(frame);
        }
        if result != Outcome::RolledBack(Cause::Busy) {
            // An `A413` may be followed by a fresh mode export.
            self.flip_modes = Some(self.iomfb.mode_generation);
        }
        let (_, t) = change.target;
        let _ = writeln!(LogWriter, "[disp] hdmi: mode change to {}x{}@{}mHz: {result:?}", t.width, t.height, t.refresh_mhz);
        self.change_result = Some(HdmiModeResult { code, new_swapchain });
    }

    /// DCP holds its current and in-flight frames. The renderer may replace
    /// the waiting frame until the display owner claims it for submission.
    /// Held presents are logged once per reason, and an overdue swap is given up.
    pub(super) fn service_swapchain(&mut self, exchange: &iomfb::ScanoutExchange<4>) -> core::result::Result<bool, &'static str> {
        let result = self.swapchain_pass(exchange);
        // A frame or a mode change just started brings the next pass forward.
        self.publish_deadline();
        result
    }

    fn swapchain_pass(&mut self, exchange: &iomfb::ScanoutExchange<4>) -> core::result::Result<bool, &'static str> {
        if self.change.is_some() {
            return self.step_mode_change(exchange);
        }
        if !self.swapchain_enabled || self.tearing_down {
            return Ok(false);
        }
        let hold = self.kexec_block().or_else(|| (!self.follow_mode_export()).then_some("mode_export"));
        match (self.watch.hold(hold), hold) {
            (Some(_), Some(why)) => {
                DCP_QUIET.store(false, Ordering::Relaxed);
                self.log_state(format_args!("presents held: {why}"));
            }
            (Some(Some(was)), None) => {
                let _ = writeln!(LogWriter, "[disp] hdmi: presents resume, no longer held by {was}");
            }
            _ => {}
        }
        if hold.is_some() {
            return Ok(false);
        }
        self.check_swap_in_flight(exchange);
        let mut offered = false;
        for frame in &self.free_frames {
            offered |= exchange.offer(frame.slot);
        }
        if offered { super::super::apple_jit::scanout_offered(); }
        self.present_queued(exchange)
    }

    /// Gives up on a swap whose `D590` is overdue while the renderer has a newer frame, so the
    /// screen moves on. Its buffer stays mapped and parked, as the DCP may still scan it; a
    /// late `D590` puts it back on screen.
    fn check_swap_in_flight(&mut self, exchange: &iomfb::ScanoutExchange<4>) {
        let unplugged = self.iomfb.hotplug == Some(0);
        match self.watch.check(TimerClock.now_ns(), self.swaps.pending() != 0, exchange.queued().is_some(), unplugged) {
            SwapWait::OnTime => {}
            SwapWait::Unplugged { swap_id, waited_ns } => {
                DCP_QUIET.store(false, Ordering::Relaxed);
                self.log_state(format_args!("swap {swap_id} has no D590 after {} ms; the monitor is unplugged, waiting for it", waited_ns / MS));
            }
            SwapWait::Overdue { swap_id, waited_ns } => {
                DCP_QUIET.store(false, Ordering::Relaxed);
                self.log_state(format_args!("swap {swap_id} has no D590 after {} ms; giving it up", waited_ns / MS));
                while self.swaps.expire().is_some() {}
            }
        }
    }

    /// Carries the running mode across a mode export the pipe did not ask for (a monitor
    /// coming back, a re-export by the DCP) when the new export still lists it, logged once
    /// per export. False while presents must wait: the export still streams, or it no longer
    /// lists the running mode and a mode change has to pick another.
    fn follow_mode_export(&mut self) -> bool {
        let generation = self.iomfb.mode_generation;
        let (Some(modes), Some((color, timing))) = (self.flip_modes, self.mode) else { return true };
        if modes == generation {
            return true;
        }
        if self.iomfb.has_staged_property() || self.export_seen == Some(generation) {
            return false;
        }
        self.export_seen = Some(generation);
        let listed = iomfb::ranked_modes(&self.iomfb.timings, &self.iomfb.timing_color_modes, &self.iomfb.colors).iter().any(|(c, t)| {
            (c.id, t.id, t.width, t.height, t.refresh_mhz) == (color.id, timing.id, timing.width, timing.height, timing.refresh_mhz)
        });
        let _ = writeln!(
            LogWriter,
            "[disp] hdmi: mode export {modes} -> {generation} (hotplug={:x?}, {} timings) {} {}x{}@{}mHz (timing={} colour={})",
            self.iomfb.hotplug, self.iomfb.timings.len(), if listed { "still lists" } else { "no longer lists; presents wait for a mode change:" },
            timing.width, timing.height, timing.refresh_mhz, timing.id, color.id
        );
        if listed {
            self.flip_modes = Some(generation);
        }
        listed
    }

    /// Posts the renderer's newest completed frame once the DCP holds no swap in flight.
    fn present_queued(&mut self, exchange: &iomfb::ScanoutExchange<4>) -> core::result::Result<bool, &'static str> {
        if self.swaps.pending() != 0 { return Ok(false); }
        let Some(slot) = exchange.take_queued() else { return Ok(false) };
        let result = self.present(slot);
        exchange.finish(slot);
        result
    }

    /// Returns a retired off-screen swapchain buffer `(slot, handoff)` when no flip is pending.
    pub(super) fn acquire_backbuffer(&self) -> Option<(usize, HdmiScanoutHandoff)> {
        if !self.swapchain_enabled || self.tearing_down || self.swaps.pending() != 0 || !self.can_quiesce_cleanly() {
            return None;
        }
        self.free_frames.last().map(|f| (f.slot, f.handoff()))
    }

    /// Submits a persistent swapchain buffer (`slot`) via `A406` + `A408`. Returns `Ok(true)` once
    /// posted to DCP (`D590` completes asynchronously in [`Self::poll`]).
    pub(super) fn present(&mut self, slot: usize) -> core::result::Result<bool, &'static str> {
        if !self.swapchain_enabled || self.tearing_down {
            return Err("HDMI swapchain not active");
        }
        if self.swaps.pending() != 0 {
            return Ok(false);
        }
        self.follow_mode_export();
        let Some(modes) = self.flip_modes else {
            return Err("HDMI swapchain missing mode generation");
        };
        if !self.mode_still_current(modes) {
            return Err("HDMI mode superseded");
        }
        if !self.swaps.try_reserve() || self.retained.try_reserve(1).is_err() {
            return Err("HDMI swap bookkeeping out of memory");
        }
        let Some(pos) = self.free_frames.iter().position(|f| f.slot == slot) else {
            return Err("HDMI swapchain slot not free");
        };
        let frame = self.free_frames.remove(pos);
        match self.submit_frame(frame, (self.output_width, self.output_height), modes) {
            Ok(_) => {
                self.flips_submitted += 1;
                Ok(true)
            }
            Err((frame, e)) => {
                self.free_frames.extend(frame);
                Err(e)
            }
        }
    }

    /// `A406` and the swap submit for one mapped frame the DCP does not hold, scaled to `dst`
    /// (zero: the frame's own size). Returns the swap id once posted; a frame that was not
    /// handed to the DCP comes back with the error.
    fn submit_frame(&mut self, frame: Frame, dst: (u32, u32), modes: u32) -> core::result::Result<u32, (Option<Frame>, &'static str)> {
        let verbose = self.flips_submitted < 3 || self.change.is_some();
        let slot = frame.slot;
        let start_out = self
            .call_quiet("swap_start", sel::SWAP_START, &calls::swap_start_input(), 8, verbose)
            .map(|o| calls::pair_output(&o));
        let Some((swap_id, start_status)) = start_out.filter(|&(id, st)| id != 0 && st == 0) else {
            DCP_QUIET.store(false, Ordering::Relaxed);
            return Err((Some(frame), "HDMI swap_start rejected"));
        };
        if !self.swaps.can_submit(swap_id) {
            DCP_QUIET.store(false, Ordering::Relaxed);
            return Err((Some(frame), "HDMI stale swap_id"));
        }
        let (w, h) = (frame.width, frame.height);
        let Some(surface) = SurfaceContents::try_linear(frame.surface_id, w, h, iomfb::FOURCC_BGRA) else {
            return Err((Some(frame), "HDMI invalid surface dimensions"));
        };
        let dst_w = if dst.0 != 0 { dst.0 } else { w };
        let dst_h = if dst.1 != 0 { dst.1 } else { h };
        let mut rec = SwapRec::scaled(swap_id, surface.surface_id, w, h, dst_w, dst_h);
        rec.completed = 1;
        rec.map_dcp = false;
        let freq = crate::arch::arm64::timer::freq_hz().max(1);
        let ts = ((u128::from(crate::arch::arm64::timer::counter()) * 24_000_000 / u128::from(freq)) as u64)
            .wrapping_add(24_000);
        let Some((layout, input)) = self.swap_layout().and_then(|layout| {
            let input = iomfb::try_swap_submit_input(
                layout,
                &rec,
                &[Some(surface), None, None, None],
                [frame.disp_iova, 0, 0, 0],
                [0u64; 4],
                [0, 0, 1, 1, 1, 0, 1, 0],
                ts,
            )?;
            Some((layout, input))
        }) else {
            return Err((Some(frame), "HDMI swap_submit encode failed"));
        };
        let mut posted = false;
        let submit_res = match self.link.as_mut().filter(|l| l.is_ready()) {
            Some(link) => Some(self.iomfb.call_swap_submit_sel(
                link,
                layout.selector,
                swap_id,
                modes,
                &input,
                iomfb::SWAP_SUBMIT_OUT_LEN,
                &mut posted,
            )),
            None => None,
        };
        let (ok, w1, submit_status) = match submit_res {
            Some(Ok(o)) => calls::swap_submit_output(&o),
            Some(Err(e)) => {
                DCP_QUIET.store(false, Ordering::Relaxed);
                let _ = writeln!(LogWriter, "[disp] hdmi: flip swap {swap_id} {} -> Err({e:?}) posted={posted}", layout.selector);
                if posted {
                    if let Err(rejected) = self.swaps.submit(swap_id, frame) {
                        self.retain_pinned(rejected);
                    }
                    return Err((None, "HDMI swap_submit_main failed"));
                }
                self.absorb_swaps();
                return Err((Some(frame), "HDMI swap_submit_main failed"));
            }
            None => {
                DCP_QUIET.store(false, Ordering::Relaxed);
                return Err((Some(frame), "HDMI DCPLink unavailable"));
            }
        };
        if verbose || submit_status != 0 {
            let _ = writeln!(
                LogWriter,
                "[disp] hdmi: flip swap {swap_id} slot={slot} start_st={start_status:#x} submit ok={ok} w1={w1:#x} status={submit_status:#x}"
            );
        }
        if let Err(rejected) = self.swaps.submit(swap_id, frame) {
            DCP_QUIET.store(false, Ordering::Relaxed);
            self.retain_pinned(rejected);
            return Err((None, "HDMI duplicate swap_id rejected"));
        }
        if submit_status == 0 {
            self.watch.posted(swap_id, TimerClock.now_ns());
            Ok(swap_id)
        } else {
            DCP_QUIET.store(false, Ordering::Relaxed);
            self.swaps.abort(swap_id);
            self.absorb_swaps();
            Err((None, "HDMI swap_submit_main rejected"))
        }
    }

    pub(super) fn flip_counts(&self) -> (u64, u64) {
        (self.flips_submitted, self.flips_completed)
    }

    fn absorb_swaps(&mut self) {
        for ev in self.iomfb.take_swap_events() {
            match ev {
                SwapEvent::Complete(c) => {
                    let ours = self.swaps.complete(c.swap_id, c.displayed);
                    if let Some(change) = self.change.as_mut() {
                        change.seq.swap_event(c.swap_id, c.displayed);
                    }
                    if ours && c.displayed {
                        use super::super::apple_trace::{self, Event};
                        super::super::apple_jit::record_vsync(TimerClock.now_ns());
                        apple_trace::sample(Event::Displayed, 1);
                        self.displayed = true;
                        self.flips_completed += 1;
                        self.status = "HDMI scanout live (D590 displayed)";
                        self.handoff = self.swaps.on_screen().map(Frame::handoff);
                    }
                    let verbose = !self.swapchain_enabled || self.flips_completed <= 4 || !c.displayed || !ours || self.change.is_some();
                    if verbose {
                        let _ = writeln!(
                            LogWriter,
                            "[disp] hdmi: D590 swap {} displayed={} ours={ours} outstanding={} flips={}",
                            c.swap_id, c.displayed, self.swaps.outstanding(), self.flips_completed
                        );
                    }
                    if self.swapchain_enabled && self.flips_completed >= 4 && self.change.is_none() {
                        DCP_QUIET.store(true, Ordering::Relaxed);
                    }
                }
                SwapEvent::Aborted(id) => {
                    DCP_QUIET.store(false, Ordering::Relaxed);
                    self.swaps.abort(id);
                    if let Some(change) = self.change.as_mut() {
                        change.seq.swap_event(id, false);
                    }
                }
                SwapEvent::HeadOfLine(id) => {
                    if !self.swapchain_enabled || self.flips_completed <= 4 {
                        let _ = writeln!(LogWriter, "[disp] hdmi: D581 head-of-line swap {id}");
                    }
                }
            }
        }
        while let Some(f) = self.swaps.pop_retired() {
            if self.swapchain_enabled && !self.tearing_down && !self.iomfb.dart_faulted && !self.iomfb.lifecycle_fault {
                self.shelve(f);
            } else {
                self.retire(f);
            }
        }
    }

    fn retain_pinned(&mut self, f: Frame) {
        self.iomfb.dart_faulted = true;
        if self.retained.try_reserve(1).is_ok() {
            self.retained.push(f.buf);
        } else {
            core::mem::forget(f.buf);
        }
    }

    /// A frame superseded by a later `D590` (or pre-submit failure): retain untouched on any
    /// sticky/current DART fault or SError; otherwise unmap from both DARTs and recheck before free.
    fn retire(&mut self, f: Frame) {
        if let Some(buf) = self.unmap_frame(f) {
            AppleDma.free(buf);
        }
    }

    /// Takes a frame the DCP no longer reads out of both DARTs and hands its memory back. On a
    /// fault before or after, the memory is retained until teardown instead.
    fn unmap_frame(&mut self, f: Frame) -> Option<AppleDmaBuf> {
        let keep_buf = |retained: &mut Vec<AppleDmaBuf>, buf: AppleDmaBuf| {
            if retained.try_reserve(1).is_ok() {
                retained.push(buf);
            } else {
                core::mem::forget(buf);
            }
        };
        let pre_fault = self.iomfb.dart_faulted
            || self.checks.iter().any(|c| c.fault().is_some())
            || self.scan.borrow().error_status().is_some()
            || self.fw.borrow().dart.error_status().is_some()
            || apple_hw::serror_pending();
        if pre_fault {
            self.iomfb.dart_faulted = true;
            keep_buf(&mut self.retained, f.buf);
            return None;
        }
        let disp = self.scan.borrow_mut().unmap(f.disp_iova, f.len);
        let disp16 = self.scan16.borrow_mut().as_mut().map_or(Ok(()), |s16| s16.unmap(f.disp_iova, f.len));
        let dcp = self.fw.borrow_mut().dart.unmap(f.dcp_iova, f.len);
        let post_fault = self.checks.iter().any(|c| c.fault().is_some())
            || self.scan.borrow().error_status().is_some()
            || self.scan16.borrow().as_ref().is_some_and(|s| s.error_status().is_some())
            || self.fw.borrow().dart.error_status().is_some()
            || apple_hw::serror_pending();
        if disp.is_ok() && disp16.is_ok() && dcp.is_ok() && !post_fault {
            if let Some(i) = DISP_SLOTS.iter().position(|&(at, _)| at == f.disp_iova) {
                self.disp_slots &= !(1 << i);
            }
            Some(f.buf)
        } else {
            if post_fault {
                self.iomfb.dart_faulted = true;
            }
            keep_buf(&mut self.retained, f.buf);
            None
        }
    }

    /// The longest gap between passes when no mailbox interrupt arrives: 1 ms while a phase, a
    /// mode change or a queued AFK send advances on the timer, else what the interrupt has earned.
    fn poll_interval(&self, now: u64) -> u64 {
        if self.stepping || self.change.is_some() || self.hub.borrow().tx_queued() { return MS; }
        let trusted = self.rx_irq.as_ref().is_some_and(|irq| irq.armed && irq.trust.is_live());
        if self.swaps.pending() != 0 { return if trusted { IRQ_SWAP_GUARD_NS } else { MS }; }
        match &self.rx_irq {
            // Messages have no timers behind them: a proven line needs no pace after the last one.
            Some(_) if trusted => GUARD_NS,
            Some(irq) => irq.trust.interval(false, now),
            None => self.unrouted.interval(false, now),
        }
    }

    /// Services the DCP (callbacks, port requests, swap completions) when its mailbox receive
    /// interrupt fired, else once [`Self::poll_interval`] has passed.
    pub(super) fn poll(&mut self) {
        let now = TimerClock.now_ns();
        let woken = self.rx_irq.as_ref().is_some_and(RxIrq::fired);
        if !woken && now.wrapping_sub(self.last_poll) < self.poll_interval(now) {
            self.publish_deadline();
            return;
        }
        self.last_poll = now;
        let useful = {
            let hub = self.hub.borrow();
            let pending = hub.inbox_pending();
            match self.rx_irq.as_mut() {
                Some(irq) => irq.judge(woken, pending, hub.drains, now),
                None => { self.unrouted.judge(false, pending, now); true }
            }
        };
        if !self.iomfb.dart_faulted && self.checks.iter().any(|c| c.fault().is_some()) {
            let errs: Vec<_> = self.checks.iter().filter_map(|c| c.fault().map(|f| (c.name, f))).collect();
            let _ = writeln!(LogWriter, "[disp] hdmi: DART fault during poll {errs:x?}");
            self.iomfb.dart_faulted = true;
        }
        match self.link.as_mut().filter(|l| l.is_ready()) {
            Some(link) => { let _ = link.poll(&mut self.iomfb); }
            None => {
                let mut hub = self.hub.borrow_mut();
                hub.link_closed = self.link.is_some();
                hub.pump();
            }
        }
        self.absorb_swaps();
        if self.iomfb.mode_export_attempted
            || self.iomfb.has_staged_property()
            || !self.iomfb.timings.is_empty()
            || self.iomfb.timing_exports > 0
            || self.iomfb.color_exports > 0
            || self.link.as_ref().is_some_and(|l| !l.is_ready())
        {
            self.stayed_off_gen = None;
        }
        {
            let hub = self.hub.borrow();
            if hub.kit.state() != BootState::Running || hub.kit.mailbox().mmio().session_fault.get() {
                self.stayed_off_gen = None;
                self.iomfb.mark_active();
                self.iomfb.lifecycle_fault = true;
            }
        }
        self.stepping = self.step_scanout();
        // Only under the scheduler, where the interrupt wakes `apple-svc`; boot loops poll.
        let scheduled = crate::arch::arm64::sched_arm64::thread_current() != 0;
        if let Some(irq) = self.rx_irq.as_mut().filter(|irq| scheduled && !irq.trust.is_off()) {
            let hub = self.hub.borrow();
            // The source is level-sensitive: arm only once the mailbox is drained, else the
            // next pass comes on the 1 ms timer.
            irq.armed = false;
            if !hub.inbox_pending() {
                irq.seen = media::hits(Engine::Dcp);
                irq.drains = hub.drains;
                irq.armed = media::arm_after(Engine::Dcp, useful);
            }
            irq.trust.set_armed(irq.armed);
        }
        self.publish_deadline();
    }

    fn publish_deadline(&self) {
        apple_jit::note_deadline(self.last_poll.saturating_add(self.poll_interval(TimerClock.now_ns())));
    }

    fn off_confirmed(
        s: &IomfbState,
        off_before: u32,
        stayed_off_gen: Option<u32>,
        teardown_dout_off: bool,
        displayed: bool,
        outstanding: usize,
    ) -> bool {
        let unpowered = stayed_off_gen == Some(s.active_generation)
            && teardown_dout_off
            && !displayed
            && outstanding == 0
            && s.timing_exports == 0
            && s.color_exports == 0
            && !s.mode_export_attempted
            && !s.has_staged_property()
            && s.timings.is_empty()
            && s.power_state.is_none()
            && s.dart_power.is_none();
        let gen = Some(s.active_generation);
        let off = (s.power_off_signals > off_before && s.power_off_generation == gen)
            || (s.power_state == Some((false, false)) && s.power_off_generation == gen)
            || unpowered;
        let dart_off = (s.dart_power == Some((false, false)) && s.dart_off_generation == gen) || unpowered;
        off && dart_off
    }

    fn rtkit_session_clean(&self) -> bool {
        let hub = self.hub.borrow();
        hub.kit.state() == BootState::Running
            && !hub.kit.mailbox().mmio().session_fault.get()
            && hub.phy.as_ref().is_none_or(PhyRegs::ok)
            && hub.fault.is_none()
    }

    /// Tears down the opened AV/DP controllers and DPTX port while `DCPLink` stays alive so any
    /// `D575(0)` / `D576` callbacks triggered by `HotPlugDetectChange(false)` are answered.
    fn close_services_while_linked(&mut self) {
        let port_ch = {
            let mut hub = self.hub.borrow_mut();
            let av_ch = hub.opened_av.take();
            let port_ch = hub.opened_port.take();
            for &(ep, ch) in &hub.opened_channels.clone() {
                if ep == EP_AV_CONTROLLER && Some(ch) != av_ch {
                    if let Some(payload) = try_arg_payload(0x20, 0) {
                        let _ = hub.command(ep, ch, AV_SET_POWER, 0, &payload, "dp controller power off", false);
                    }
                }
            }
            if let Some(ch) = av_ch {
                if let Some(payload) = try_arg_payload(0x20, 0) {
                    let _ = hub.command(EP_AV_CONTROLLER, ch, AV_SET_POWER, 0, &payload, "controller power off", false);
                }
            }
            if let Some(ch) = port_ch {
                let _ = hub.port_command(ch, ApPortCommand::HotPlugDetectChange(false));
                let _ = hub.port_command(ch, ApPortCommand::InterruptRequest);
            }
            port_ch
        };
        let deadline = TimerClock.now_ns().wrapping_add(400 * MS);
        while TimerClock.now_ns().wrapping_sub(deadline) >= (1u64 << 63) {
            let _ = self.service(20 * MS, |_| false);
            let done = {
                let hub = self.hub.borrow();
                self.iomfb.hotplug == Some(0) && hub.watch.deactivated > 0
            };
            if done { break; }
        }
        {
            let mut hub = self.hub.borrow_mut();
            if let Some(ch) = port_ch {
                let _ = hub.port_call(ch, ApPortCommand::ConnectTo(PortAttributes::decode(0)));
                let _ = hub.port_call(ch, ApPortCommand::DisplayRelease);
                let _ = hub.port_call(ch, ApPortCommand::Close);
            }
            let chs = core::mem::take(&mut hub.opened_channels);
            for (ep, ch) in chs.into_iter().rev() {
                hub.close_channel(ep, ch);
            }
        }
        let _ = self.service(80 * MS, |_| false);
    }

    /// §8.4 teardown. Frees every buffer only after the display is off, all swaps settled,
    /// the endpoints and RTKit are quiesced, both DARTs are released and no DART fault or
    /// SError appeared; otherwise retains all DMA and leaves `DMA_OWNER_DCP` set (kexec stays
    /// refused), naming the failed checks in one `teardown unclean` line.
    pub(super) fn teardown(mut self) -> core::result::Result<(), &'static str> {
        if self.rx_irq.take().is_some() {
            media::disarm(Engine::Dcp);
        }
        DCP_QUIET.store(false, Ordering::Relaxed);
        self.tearing_down = true;
        self.swapchain_enabled = false;
        self.swapchain_buffers = None;
        self.handoff = None;
        self.iomfb.begin_shutdown();
        if let Some(frame) = self.take_scanout_frame() {
            self.retire(frame);
        }
        // Each check holds unless it ran and failed; a clean teardown needs every one.
        let mut sess_clean = self.rtkit_session_clean();
        if !sess_clean {
            self.stayed_off_gen = None;
            self.iomfb.mark_active();
            self.iomfb.lifecycle_fault = true;
        }
        let (mut cancel_ok, mut abort_ok, mut pwr_off_ok, mut dout_off, mut shut_sig_ok) = (true, true, true, true, true);
        let (mut idle_cb, mut confirmed, mut pending_ok, mut link_ok) = (true, true, true, true);
        let mut teardown_dout = None;
        let link_started = self.hub.borrow().link_started;
        match self.link.as_ref().map(|l| l.is_ready() && !l.has_pending()) {
            Some(true) => {
                let stray_acks_start = if let Some(link) = self.link.as_mut() {
                    link.set_wait_budget(LINK_TIMEOUT_NS, None);
                    link.set_reject_stray_acks(true);
                    link.stats.stray_acks
                } else {
                    0
                };
                // Snapshot D002 count and clear cached off indications before powering down IOMFB
                // and closing services, so either step's D576(false, false) + D572(false, false)
                // confirms power-off without stale pre-teardown evidence. Power off IOMFB while the
                // port link is still live so VFTG/link teardown avoids HSYNC_MISSING IRQ.
                let off_before = self.iomfb.power_off_signals;
                self.iomfb.clear_off_evidence();
                cancel_ok = self.call_guarded("swap_cancel_all", sel::SWAP_CANCEL_ALL, &calls::u64_input(0), 4).is_some_and(|o| word(&o, 0) == 0);
                abort_ok = self.call_guarded("abort_swaps", sel::ABORT_SWAPS, &calls::u64_input(0), 4).is_some_and(|o| word(&o, 0) == 0);
                let _ = self.call_guarded_on_drained(
                    "set_power_state(off-soft)",
                    sel::SET_POWER_STATE,
                    &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xaa, 0xaa, 0xaa],
                    8,
                    |_| true,
                );
                pwr_off_ok = self.call_guarded_on_drained(
                    "set_power_state(off)",
                    sel::SET_POWER_STATE,
                    &calls::set_power_state_input(false),
                    8,
                    |_| true,
                ).is_some_and(|o| o.len() >= 8 && word(&o, 4) == 0);
                let _ = self.call_guarded("set_display_device(0)", dcplink::Selector::new(b"A411"), &0u32.to_le_bytes(), 4);
                self.close_services_while_linked();
                teardown_dout = self.call_guarded("get_digital_out_state(off)", sel::GET_DIGITAL_OUT_STATE, &calls::get_digital_out_state_input(), 8);
                dout_off = teardown_dout.as_ref().is_some_and(|o| o.len() >= 8 && word(o, 0) == 0 && word(o, 4) == 0);
                if !dout_off {
                    self.stayed_off_gen = None;
                }
                shut_sig_ok = self.call_guarded_terminal("link_shutdown_signal", sel::LINK_SHUTDOWN_SIGNAL, &calls::link_shutdown_input(false, false), 0).is_some();
                if !self.rtkit_session_clean() || self.link.as_ref().is_some_and(|l| !l.is_ready() || l.stats.stray_acks != stray_acks_start) {
                    self.stayed_off_gen = None;
                    self.iomfb.mark_active();
                    self.iomfb.lifecycle_fault = true;
                    sess_clean = false;
                }
                let stayed_off_gen = self.stayed_off_gen.filter(|_| self.attempts == 0);
                let wait_start = TimerClock.now_ns();
                idle_cb = false;
                loop {
                    self.absorb_swaps();
                    if !self.rtkit_session_clean() || self.link.as_ref().is_some_and(|l| !l.is_ready() || l.stats.stray_acks != stray_acks_start) {
                        self.stayed_off_gen = None;
                        self.iomfb.mark_active();
                        self.iomfb.lifecycle_fault = true;
                        sess_clean = false;
                        break;
                    }
                    let pending_now = self.swaps.pending();
                    let outstanding_now = self.swaps.outstanding();
                    let displayed_now = self.displayed;
                    if Self::off_confirmed(&self.iomfb, off_before, stayed_off_gen, dout_off, displayed_now, outstanding_now)
                        && pending_now == 0
                    {
                        let drained = self.service(0, |_| true);
                        self.absorb_swaps();
                        if drained
                            && self.rtkit_session_clean()
                            && self.link.as_ref().is_some_and(|l| l.is_ready() && l.stats.stray_acks == stray_acks_start)
                            && Self::off_confirmed(&self.iomfb, off_before, stayed_off_gen, dout_off, self.displayed, self.swaps.outstanding())
                            && self.swaps.pending() == 0
                        {
                            idle_cb = true;
                            break;
                        }
                    }
                    let elapsed = TimerClock.now_ns().wrapping_sub(wait_start);
                    if elapsed >= 500 * MS || self.link.as_ref().is_none_or(|l| !l.is_ready()) {
                        break;
                    }
                    let rem = (500 * MS).saturating_sub(elapsed);
                    let _ = self.service(rem, |s| {
                        (pending_now > 0 && !s.swap_events.is_empty())
                            || (pending_now == 0 && Self::off_confirmed(s, off_before, stayed_off_gen, dout_off, displayed_now, outstanding_now))
                    });
                }
                self.absorb_swaps();
                if !self.rtkit_session_clean() || self.link.as_ref().is_some_and(|l| !l.is_ready() || l.stats.stray_acks != stray_acks_start) {
                    self.stayed_off_gen = None;
                    self.iomfb.mark_active();
                    self.iomfb.lifecycle_fault = true;
                    sess_clean = false;
                }
                let s = &self.iomfb;
                confirmed = Self::off_confirmed(s, off_before, stayed_off_gen, dout_off, self.displayed, self.swaps.outstanding());
                let pending = self.swaps.pending();
                let _ = writeln!(LogWriter, "[disp] hdmi: display off: idle={idle_cb} confirmed={confirmed} dout_off={dout_off} stayed_off={} D002+{} D576={:?} D572={:?} displayed={} pending={} outstanding={}",
                    stayed_off_gen == Some(s.active_generation), s.power_off_signals - off_before, s.power_state, s.dart_power, self.displayed, pending, self.swaps.outstanding());
                pending_ok = pending == 0;
                link_ok = self.link.as_ref().is_none_or(|l| l.is_ready() && !l.has_pending() && l.stats.stray_acks == stray_acks_start);
            }
            Some(false) => {
                let _ = writeln!(LogWriter, "[disp] hdmi: DCPLink broken; its buffer may still be in use");
                link_ok = false;
            }
            None => {
                if link_started {
                    let _ = writeln!(LogWriter, "[disp] hdmi: EP_DCPLINK started without link teardown");
                    link_ok = false;
                }
            }
        }
        let (rtkit_ok, unambiguous, dart_ok, lifecycle_ok) =
            (self.rtkit_ok, !self.iomfb.ambiguous_swap_abort, !self.iomfb.dart_faulted, !self.iomfb.lifecycle_fault);
        let Self { hub, asc, fw, scan, scan16, link, iomfb, mut swaps, free_frames, retained, checks, phy_boot, .. } = self;
        drop(iomfb);
        drop(link);
        let keep_all = |hub: Option<Rc<RefCell<Hub>>>, fw: Option<Rc<RefCell<FwDmaState>>>, scan: Option<Rc<RefCell<Stream>>>, scan16: Option<Rc<RefCell<Option<Stream>>>>, swaps: SwapTracker<Frame>, free_frames: Vec<Frame>, retained: Vec<AppleDmaBuf>, reason| {
            core::mem::forget((hub, fw, scan, scan16, swaps, free_frames, retained));
            pin(reason)
        };
        let Ok(hub) = Rc::try_unwrap(hub) else {
            return keep_all(None, Some(fw), Some(scan), Some(scan16), swaps, free_frames, retained, "display hub still shared");
        };
        let mut hub = hub.into_inner();
        hub.link_active = false;
        hub.link_closed = true;
        hub.kit.mailbox().mmio().arm_shutdown_monitor();
        let shut_ok = hub.shutdown_endpoints();
        let hub_ok = hub.fault.is_none() && !hub.ool_seen && hub.svcs.iter().all(|s| !s.broken && !s.ool_seen);
        let pre_cpu_stat = asc.read(mailbox::ASC_CPU_STATUS).unwrap_or(0);
        let (quiet, rtkit_clean) = super::quiesce_rtkit(&mut hub.kit, "hdmi", &mut LogWriter);
        let quiet_ok = quiet.is_ok();
        let _ = writeln!(LogWriter, "[disp] hdmi: RTKit quiesce={quiet:?} clean={rtkit_clean} allocations={}", fw.borrow().alloc_count);
        if !quiet_ok {
            let mb = hub.kit.mailbox();
            let r = mb.regs();
            let _ = writeln!(LogWriter, "[disp] hdmi: quiesce fail ap_pwr={:#x} iop_pwr={:#x} A2I={:#x} I2A={:#x} CPU_CTRL={:#x} CPU_STAT={pre_cpu_stat:#x}->{:#x}",
                hub.kit.ap_power(), hub.kit.iop_power(), mb.mmio().r32(r.a2i_control), mb.mmio().r32(r.i2a_control),
                asc.read(mailbox::ASC_CPU_CONTROL).unwrap_or(0), asc.read(mailbox::ASC_CPU_STATUS).unwrap_or(0));
            for &(tx, ep, data) in hub.kit.trace() {
                let _ = writeln!(LogWriter, "[disp] q{} ep={ep:#x} {data:#018x}", if tx { "TX" } else { "RX" });
            }
        }
        let mut phy_ok = true;
        if let (Some(bus), Some(saved)) = (hub.phy.as_mut(), phy_boot.as_ref()) {
            if quiet_ok {
                phy_ok = restore_phy(bus, saved);
            } else {
                let _ = writeln!(LogWriter, "[disp] dptx-phy left as is: DCP not quiesced");
            }
        }
        drop(hub);
        let pre_faults = (fw.borrow().dart.error_status(), scan.borrow().error_status(), scan16.borrow().as_ref().and_then(|s| s.error_status()));
        let reg_fault = checks.iter().find_map(|c| c.fault().map(|f| (c.name, f)));
        let pre_faults_ok = pre_faults == (None, None, None) && reg_fault.is_none();
        if !pre_faults_ok {
            let _ = writeln!(LogWriter, "[disp] hdmi: DART status before release (dcp, disp)={pre_faults:x?} reg={reg_fault:x?}");
        }
        let log_unclean = |flags: &[(&str, bool)]| {
            let _ = write!(LogWriter, "[disp] hdmi: teardown unclean: failed=");
            for (i, &(name, _)) in flags.iter().filter(|f| !f.1).enumerate() {
                let _ = write!(LogWriter, "{}{name}", if i == 0 { "" } else { "," });
            }
            let _ = writeln!(LogWriter, " teardown_dout={teardown_dout:x?} pre_faults={pre_faults:x?}");
        };
        let flags = [
            ("rtkit_ok", rtkit_ok), ("sess_clean", sess_clean), ("cancel_ok", cancel_ok), ("abort_ok", abort_ok),
            ("pwr_off_ok", pwr_off_ok), ("dout_off", dout_off), ("shut_sig_ok", shut_sig_ok), ("idle_cb", idle_cb),
            ("confirmed", confirmed), ("pending_ok", pending_ok), ("link_ok", link_ok), ("unambiguous", unambiguous),
            ("dart_ok", dart_ok), ("lifecycle_ok", lifecycle_ok), ("shut_ok", shut_ok), ("hub_ok", hub_ok),
            ("quiet_ok", quiet_ok), ("rtkit_clean", rtkit_clean), ("phy_ok", phy_ok), ("pre_faults_ok", pre_faults_ok),
            ("serror_ok", !apple_hw::serror_pending()),
        ];
        if flags.iter().any(|f| !f.1) {
            log_unclean(&flags);
            return keep_all(None, Some(fw), Some(scan), Some(scan16), swaps, free_frames, retained, "display shutdown incomplete; DMA retained, kexec disabled");
        }
        let Ok(state) = Rc::try_unwrap(fw) else {
            return keep_all(None, None, Some(scan), Some(scan16), swaps, free_frames, retained, "DCP DMA still referenced");
        };
        let Ok(scan) = Rc::try_unwrap(scan) else {
            let _ = keep_all(None, None, None, Some(scan16), swaps, free_frames, retained, "scan DART still referenced");
            core::mem::forget(state);
            return Err("scan DART still referenced");
        };
        let scan = scan.into_inner();
        let Ok(scan16) = Rc::try_unwrap(scan16) else {
            let _ = keep_all(None, None, None, None, swaps, free_frames, retained, "scan16 DART still referenced");
            core::mem::forget((state, scan));
            return Err("scan16 DART still referenced");
        };
        let scan16 = scan16.into_inner();
        let FwDmaState { dart, buffers, .. } = state.into_inner();
        if let Err((scan, e)) = scan.release() {
            let _ = writeln!(LogWriter, "[disp] hdmi: dart-disp release {e:?}");
            core::mem::forget(buffers);
            core::mem::forget(scan);
            core::mem::forget(scan16);
            core::mem::forget((swaps, free_frames, retained));
            return pin("display shutdown incomplete; DMA retained, kexec disabled");
        }
        if let Some(s16) = scan16 {
            if let Err((s16, e)) = s16.release() {
                let _ = writeln!(LogWriter, "[disp] hdmi: dart-disp sid16 release {e:?}");
                core::mem::forget(buffers);
                core::mem::forget(s16);
                core::mem::forget((swaps, free_frames, retained));
                return pin("display shutdown incomplete; DMA retained, kexec disabled");
            }
        }
        let mut fw_dma = match dart.release() {
            Ok(dma) => dma,
            Err((dart, e)) => {
                let _ = writeln!(LogWriter, "[disp] hdmi: dart-dcp release {e:?}");
                core::mem::forget((dart, buffers));
                return keep_all(None, None, None, None, swaps, free_frames, retained, "display shutdown incomplete; DMA retained, kexec disabled");
            }
        };
        // One scanout interval at 60 Hz and then some, before any fault check (§8.4).
        TimerClock.wait(25 * MS);
        let late = checks.iter().find_map(|c| c.fault().map(|f| (c.name, f)));
        let late_ok = late.is_none() && !apple_hw::serror_pending();
        if !late_ok {
            let _ = writeln!(LogWriter, "[disp] hdmi: DART faults after release {late:x?} serror={}", apple_hw::serror_pending());
            log_unclean(&[("late_ok", late_ok)]);
            core::mem::forget(buffers);
            return keep_all(None, None, None, None, swaps, free_frames, retained, "display shutdown incomplete; DMA retained, kexec disabled");
        }
        let mut freed = buffers.len() + retained.len() + free_frames.len();
        for b in buffers { fw_dma.free(b); }
        swaps.drain_after_teardown(|f| {
            freed += 1;
            AppleDma.free(f.buf);
        });
        for f in free_frames { AppleDma.free(f.buf); }
        for b in retained { AppleDma.free(b); }
        apple_hw::clear_dma_owner(apple_hw::DMA_OWNER_DCP);
        let _ = writeln!(LogWriter, "[disp] hdmi: torn down, {freed} DMA buffers freed, both DARTs restored");
        Ok(())
    }
}

fn pin(reason: &'static str) -> core::result::Result<(), &'static str> {
    apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
    let _ = writeln!(LogWriter, "[disp] hdmi: {reason}");
    Err(reason)
}
