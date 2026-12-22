//! t8132 display pipes: live HDMI scanout on the connector's pipe ([`hdmi`]) and discovery of
//! the others.
//! Only the FDT page-table carveouts and our own DMA are CPU-accessible.
use super::{apple_dma::{AppleDma, AppleDmaBuf}, apple_hw::{self, LogWriter, Regs, TimerClock}};
use apple_dart::{layout::t8110, AttachError, IoProt, LockedStream, Owner, PtWindow, PteFormat, DART_PAGE_SIZE, PTES_PER_TABLE};
use apple_hid_display::dcp::{self, AfkEndpoint, AfkError, AfkEvent, AfkLink, SharedMem};
use apple_hid_display::epic::{self, Packet};
use apple_hid_display::pcon::{PconKey, PconReport};
use apple_rtkit::{mailbox, rtkit, BootState, BufferProvider, MailboxKind, MboxMsg, Rtkit, RtkitError, RtkitEvent};
use alloc::{rc::Rc, string::String, vec, vec::Vec};
use core::cell::{Cell, Ref, RefCell};
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_core::{ arm64::PteFlags, dtb::{DtbNode, DtbView}};
use makepad_os_apple_core::apple_dart as dart;
use makepad_os_apple_core::apple_handoff::{AppleAppliedMode, APPLE_SET_MODE_ERR_UNAVAILABLE};
use makepad_os_core::{drv::{Clock, DmaAlloc, DmaMem, Mmio}, hal::HalError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayStage { Off, Discovery }

pub const fn display_stage(chip: u16) -> DisplayStage {
    if chip == 0x8132 { DisplayStage::Discovery } else { DisplayStage::Off }
}

#[path = "apple_display_hdmi.rs"]
mod hdmi;
pub use hdmi::{HdmiBufferLimits, HdmiModeResult, HdmiScanoutHandoff, HdmiSwapchainBuffer, BOOT_SWAPCHAIN_BUFFERS};

pub struct DisplayBringup {
    status: &'static str,
    hdmi: Option<hdmi::Live>,
    discovery_darts: Vec<(&'static str, Regs)>,
    discovery_faulted: bool,
    last_poll: u64,
    probed: bool,
}
impl DisplayBringup {
    pub fn offline() -> Self {
        Self { status: "offline", hdmi: None, discovery_darts: Vec::new(), discovery_faulted: false, last_poll: 0, probed: false }
    }
    /// Whether [`Self::probe_and_discover`] ran, so its DCPs may hold DMA until teardown.
    pub fn probed(&self) -> bool { self.probed }
    pub fn status(&self) -> &str { self.hdmi.as_ref().map_or(self.status, hdmi::Live::status) }
    /// The live HDMI framebuffer, once a `D590` reported it on screen; `None` after teardown.
    pub fn hdmi_scanout(&self) -> Option<HdmiScanoutHandoff> { self.hdmi.as_ref().and_then(hdmi::Live::scanout) }
    /// Initializes the persistent 2-buffer HDMI swapchain (`[slot0, slot1]`) once live.
    pub fn hdmi_init_swapchain(&mut self) -> Option<[HdmiScanoutHandoff; 2]> {
        self.hdmi.as_mut().and_then(hdmi::Live::init_swapchain)
    }
    pub fn hdmi_add_backbuffer(&mut self, slot: usize, pa_limit: u64) -> Option<HdmiScanoutHandoff> {
        self.hdmi.as_mut()?.add_backbuffer(slot, pa_limit)
    }
    pub fn hdmi_service_swapchain(&mut self, exchange: &apple_hid_display::iomfb::ScanoutExchange<4>) -> core::result::Result<bool, &'static str> {
        let Some(live) = self.hdmi.as_mut() else { return Ok(false) };
        live.service_swapchain(exchange)
    }
    /// Returns a retired off-screen swapchain buffer `(slot, handoff)` when no flip is pending.
    pub fn hdmi_acquire_backbuffer(&self) -> Option<(usize, HdmiScanoutHandoff)> {
        self.hdmi.as_ref().and_then(hdmi::Live::acquire_backbuffer)
    }
    /// Presents a swapchain buffer slot via `A406` + `A408`; `D590` retires the previous frame asynchronously.
    pub fn hdmi_present(&mut self, slot: usize) -> core::result::Result<bool, &'static str> {
        match self.hdmi.as_mut() {
            Some(live) => live.present(slot),
            None => Err("HDMI display offline"),
        }
    }
    /// The monitor's identity and modes as an `MKPADM01` record, once the HDMI swapchain runs.
    pub fn hdmi_display_modes(&self, handoff_crc: u32, set_mode_delta: i32) -> Option<Vec<u8>> {
        self.hdmi.as_ref()?.display_modes(handoff_crc, set_mode_delta)
    }
    /// Starts a runtime mode change on the live HDMI pipe; returns an `APPLE_SET_MODE_*` code.
    pub fn hdmi_request_mode(&mut self, timing_id: u32, color_id: u32, limits: HdmiBufferLimits) -> i32 {
        self.hdmi.as_mut().map_or(APPLE_SET_MODE_ERR_UNAVAILABLE, |live| live.request_mode(timing_id, color_id, limits))
    }
    /// How a pending mode change ended, once.
    pub fn hdmi_take_mode_result(&mut self) -> Option<HdmiModeResult> {
        self.hdmi.as_mut()?.take_mode_result()
    }
    /// The mode the HDMI pipe runs, without its swapchain.
    pub fn hdmi_applied_mode(&self) -> AppleAppliedMode {
        self.hdmi.as_ref().map(hdmi::Live::applied_mode).unwrap_or_default()
    }
    /// The live HDMI swapchain by slot.
    pub fn hdmi_swapchain(&self) -> Vec<HdmiSwapchainBuffer> {
        self.hdmi.as_ref().map(hdmi::Live::swapchain).unwrap_or_default()
    }
    /// `(flips_submitted, flips_completed)` for the live HDMI pipe.
    pub fn hdmi_flip_counts(&self) -> (u64, u64) {
        self.hdmi.as_ref().map_or((0, 0), hdmi::Live::flip_counts)
    }
    /// `pcon` is what powering the HDMI converter found and did (§10.2), if it ran.
    pub fn probe_and_discover(dtb: &DtbView, chip: u16, boot_fb_pa: Option<u64>, pcon: Option<&PconReport>, log: &mut dyn Write) -> Self {
        if display_stage(chip) == DisplayStage::Off { return Self { probed: true, ..Self::offline() }; }
        if let Some(r) = pcon {
            let _ = writeln!(log, "[disp] pcon boot gP0f={:02x?} gP1a={:02x?} gP10={:02x?} hpd before={:?} after={:?} reset_released={} power_cycled={} writes={}",
                r.boot.get(PconKey::HdmiPower), r.boot.get(PconKey::ConverterPower), r.boot.get(PconKey::Reset),
                r.hpd_before, r.hpd_after, r.reset_released, r.power_cycled, r.writes);
        }
        let mut probe = Probe { log, partial: false, dma_pinned: false, discovery_darts: Vec::new(), hdmi: None };
        let status = match probe.run(dtb, boot_fb_pa) {
            Err(Fault::SError) => {
                let _ = writeln!(probe.log, "[disp] SERROR pending — halting display probe and disabling kexec");
                core::mem::forget(probe.hdmi.take());
                return Self {
                    status: "SError pending; kexec disabled", hdmi: None,
                    discovery_darts: probe.discovery_darts, discovery_faulted: true, last_poll: 0, probed: true,
                };
            }
            Err(Fault::Unavailable(reason) | Fault::Pinned(reason)) => reason,
            Ok(false) => "no display nodes in FDT",
            Ok(true) if probe.partial => "discovery incomplete",
            Ok(true) => "discovery complete",
        };
        let display = Self {
            status,
            hdmi: probe.hdmi.take(),
            discovery_darts: probe.discovery_darts,
            discovery_faulted: probe.dma_pinned,
            last_poll: 0,
            probed: true,
        };
        let _ = writeln!(probe.log, "[disp] {}", display.status());
        display
    }

    /// The DCP DMA a live session holds; it is returned by [`Self::quiesce_for_kexec`].
    pub fn dma_released_at_kexec(&self) -> u32 {
        if !self.discovery_faulted && self.hdmi.as_ref().is_some_and(hdmi::Live::poll_kexec_ready) {
            apple_hw::DMA_OWNER_DCP
        } else {
            0
        }
    }

    /// Services discovery DART monitoring and the live pipe's callbacks/port requests (1 ms rate limit).
    pub fn poll(&mut self) {
        let now = TimerClock.now_ns();
        if now.wrapping_sub(self.last_poll) >= 1_000_000 {
            self.last_poll = now;
            if !self.discovery_faulted && !self.discovery_darts.is_empty() {
                if let Some((name, err)) = dart_faults(&self.discovery_darts) {
                    let _ = writeln!(LogWriter, "[disp] discovery DART {name} error={err:#x} during poll; kexec disabled");
                    self.discovery_faulted = true;
                    apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
                }
            }
        }
        if let Some(live) = self.hdmi.as_mut() { live.poll(); }
    }

    pub fn quiesce_for_kexec(&mut self, _log: &mut dyn Write) -> apple_hw::Result<()> {
        if self.discovery_faulted || dart_faults(&self.discovery_darts).is_some() {
            self.discovery_faulted = true;
            self.status = "discovery DART fault; kexec disabled";
            let _ = writeln!(LogWriter, "[disp] discovery DART fault at handoff; kexec refused");
            if let Some(pinned) = self.hdmi.take() { core::mem::forget(pinned); }
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
            return Err("discovery DART fault; kexec disabled");
        }
        if let Some(live) = self.hdmi.as_ref() {
            if !live.can_quiesce_cleanly() {
                self.status = "HDMI: DART or link fault; quiesce refused";
                let _ = writeln!(LogWriter, "[disp] hdmi: quiesce refused before teardown");
                if let Some(pinned) = self.hdmi.take() {
                    core::mem::forget(pinned);
                }
                apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
                return Err("HDMI: DART or link fault; quiesce refused");
            }
        }
        if let Some(live) = self.hdmi.take() {
            match live.teardown() {
                Ok(()) => self.status = "HDMI torn down for kexec",
                Err(reason) => {
                    self.status = reason;
                    return Err(reason);
                }
            }
        }
        if dart_faults(&self.discovery_darts).is_some() {
            self.discovery_faulted = true;
            self.status = "discovery DART fault after teardown; kexec disabled";
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
            return Err("discovery DART fault after teardown; kexec disabled");
        }
        // The handoff checks the boot-wide owner bits immediately after this call.
        if apple_hw::serror_pending() { apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_SERROR); }
        Ok(())
    }

    /// Final check immediately before `exec_arm64_image` (after storage/bus quiesce):
    /// freshly samples all participating DART error registers and SError.
    pub fn final_handoff_check(&mut self, log: &mut dyn Write) -> apple_hw::Result<()> {
        if self.discovery_faulted {
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
            return Err("display DART fault latched before handoff");
        }
        if let Some((name, err)) = dart_faults(&self.discovery_darts) {
            self.discovery_faulted = true;
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
            let _ = writeln!(log, "[disp] late DART {name} error={err:#x} before exec; DMA retained");
            return Err("late display DART fault before exec");
        }
        if apple_hw::serror_pending() {
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_SERROR);
            return Err("late SError before exec");
        }
        if apple_hw::dma_owners_outstanding() != 0 {
            return Err("outstanding DMA owner before exec");
        }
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

struct Probe<'a> {
    log: &'a mut dyn Write,
    partial: bool,
    dma_pinned: bool,
    discovery_darts: Vec<(&'static str, Regs)>,
    hdmi: Option<hdmi::Live>,
}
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
        let aux_wa = phy.and_then(|n| n.prop("require-aux-phy-wa")).map_or_else(
            || dtb.machine_is("apple,t8132") && dtb.machine_is("apple,j773g"),
            |p| p.as_u32().is_none_or(|v| v != 0),
        );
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
        // Discovery first: the live pipe must not sit unserviced while another pipe is probed.
        let order = (0..live.len()).filter(|&u| u != hdmi::HDMI_UFP).chain(core::iter::once(hdmi::HDMI_UFP));
        for u in order {
            let Some((node, [fw, scan])) = live[u] else {
                self.partial = true;
                continue;
            };
            // A warm entry (PHY left on by a previous kernel) finds the DCP still holding the
            // previous kernel's DCPLink session, which does not complete a second handshake, so
            // the live pipe only runs from a cold PHY; warm entries take the RTKit-only path.
            if u == hdmi::HDMI_UFP && cold_phy {
                let wiring = hdmi::Wiring { phy, hpd, aux_wa };
                self.hdmi = self.block("hdmi", |_| hdmi::Live::start(&node, wiring, fw, scan))?;
            } else {
                self.block("discovery", |p| p.discover(&node, u, fw, scan, cold_phy))?;
            }
        }
        checked(Ok(()))?;
        if let Some((name, err)) = dart_faults(&self.discovery_darts) {
            let _ = writeln!(self.log, "[disp] discovery DART {name} error={err:#x} at end of probe; kexec disabled");
            self.dma_pinned = true;
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
            return Err(Fault::Pinned("discovery DART fault; kexec disabled"));
        }
        if self.hdmi.is_none() && !self.dma_pinned {
            apple_hw::clear_dma_owner(apple_hw::DMA_OWNER_DCP);
        }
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
        let mut powered = all_on || cpu_autopm;
        if !powered && ufp == Some(hdmi::HDMI_UFP as u32) {
            powered = self.power_pipe(node, &states)?;
        }
        if !powered {
            let _ = writeln!(self.log, "[disp] pipe ufp={ufp:?} asc={asc:#x} pmgr gated — skipping MMIO");
            return Ok(None);
        }
        for (i, (_, name, blk)) in darts.into_iter().enumerate() {
            let checks = dart_error_regs(node, i)?;
            if let Some((err_name, err)) = dart_faults(&checks) {
                let _ = writeln!(self.log, "[disp] {err_name} pre-existing error={err:#x}; kexec disabled");
                self.dma_pinned = true;
                apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
                return Err(Fault::Pinned("DART had pre-existing fault; kexec disabled"));
            }
            self.discovery_darts.extend(checks);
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

    /// Powers the HDMI pipe's gated domains on (`dcpext0` CPU `0x2a` and its parents, §10.1).
    /// Domains already on, or under the firmware's auto power management (bit 28), are left
    /// alone; nothing is powered off again, so a warm entry finds them on.
    fn power_pipe(&mut self, node: &DtbNode, states: &[Option<u32>]) -> Result<bool> {
        let bytes = node.prop("apple,pmgr-ps-reg").ok_or("missing pipe power chain")?.value;
        let (words, tail) = bytes.as_chunks::<8>();
        if words.len() != states.len() || !tail.is_empty() { return Err("invalid pipe power chain".into()); }
        for (&word, state) in words.iter().zip(states) {
            let on = state.is_some_and(|v| v & 0xf0 == 0xf0 || v & 0x1000_0000 != 0);
            if !on { checked(apple_hw::pmgr_power_on(u64::from_be_bytes(word)))?; }
        }
        let (states, all_on) = self.domains(node, "pipe")?;
        let _ = writeln!(self.log, "[disp] pipe powered pmgr={states:x?} all_on={all_on}");
        Ok(all_on)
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
        if err != 0 {
            self.dma_pinned = true;
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
            return Err(Fault::Pinned("DART had pre-existing fault; kexec disabled"));
        }
        let _ = writeln!(self.log, "[disp] config={cfg:#x} locked={} va_bits={va_bits} pa_bits={pa_bits} num_sids={num_sids} en0={en0:#x}", cfg & 1 != 0);
        let sid = u32::from_be_bytes(cell(node, "apple,dart-sid", 2, i)?);
        let mask = u32::from_be_bytes(cell(node, "apple,dart-sid-mask", 2, i)?);
        let base = u64::from_be_bytes(cell(node, "apple,dart-vm-base", 2, i)?);
        let size = u64::from_be_bytes(cell(node, "apple,dart-vm-size", 2, i)?);
        let en1 = window.regs.read(dart::ENABLE_STREAMS + 4).ok();
        let _ = writeln!(self.log, "[disp] primary={sid} sid_mask={mask:#x} vm_base={base:#x} vm_size={size:#x} en=({en0:#x},{en1:x?})");
        let streams = num_sids.min(32);
        if sid >= streams {
            let _ = writeln!(self.log, "[disp] sid={sid} outside implemented streams");
        }
        for s in 0..streams {
            let [tcr, ttbr] = self.read(&window, [dart::tcr(s as u8), dart::ttbr(s as u8)])?;
            if s != sid && tcr == 0 && ttbr == 0 && en0 & (1 << s) == 0 { continue; }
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
fn is_benign_quiesce_mgmt(data: u64) -> bool {
    let ty = rtkit::mgmt_type(data);
    let pwr = data as u16 & rtkit::PWR_STATE_MASK;
    (ty == rtkit::MGMT_AP_PWR_STATE || ty == rtkit::MGMT_IOP_PWR_STATE_ACK)
        && matches!(pwr, rtkit::PWR_OFF | rtkit::PWR_SLEEP | rtkit::PWR_QUIESCED)
}

fn is_disallowed_during_quiesce(data: u64) -> bool {
    let ty = rtkit::mgmt_type(data);
    let pwr = data as u16 & rtkit::PWR_STATE_MASK;
    matches!(ty, rtkit::MGMT_HELLO | rtkit::MGMT_HELLO_REPLY | rtkit::MGMT_EPMAP | rtkit::MGMT_STARTEP)
        || (matches!(ty, rtkit::MGMT_AP_PWR_STATE | rtkit::MGMT_IOP_PWR_STATE | rtkit::MGMT_IOP_PWR_STATE_ACK)
            && (pwr == rtkit::PWR_ON || (data as u16) == rtkit::PWR_INIT))
}

/// Register accesses through a [`DisplayRegs`] that aborted or left their window: the display's
/// own share of `apple_hw::seam_faults`, so a fault elsewhere in the SoC leaves it running.
static DISPLAY_MMIO_FAULTS: AtomicU32 = AtomicU32::new(0);

/// Faulted display register accesses since boot.
fn display_mmio_faults() -> u32 { DISPLAY_MMIO_FAULTS.load(Ordering::Relaxed) }

struct DisplayRegs {
    regs: Regs,
    /// [`DISPLAY_MMIO_FAULTS`] when this window was mapped: a later display fault fails every
    /// access through it closed.
    faults: u32,
    inbox_only: Cell<bool>,
    shutdown_monitored: Cell<bool>,
    track_session_mgmt: Cell<bool>,
    track_shutdown_mgmt: Cell<bool>,
    track_quiesce: Cell<bool>,
    ap_req_posted: Cell<bool>,
    iop_req_posted: Cell<bool>,
    ap_quiesce_acked: Cell<bool>,
    iop_quiesce_acked: Cell<bool>,
    quiesce_bad_rx: Cell<bool>,
    session_fault: Cell<bool>,
    last_i2a_w0: Cell<u64>,
    last_a2i_w0: Cell<u64>,
    boot_deadline_ns: Cell<Option<u64>>,
    boot_timed_out: Cell<bool>,
}
impl DisplayRegs {
    fn new(regs: Regs) -> Self {
        Self {
            regs,
            faults: display_mmio_faults(),
            inbox_only: Cell::new(false),
            shutdown_monitored: Cell::new(false),
            track_session_mgmt: Cell::new(false),
            track_shutdown_mgmt: Cell::new(false),
            track_quiesce: Cell::new(false),
            ap_req_posted: Cell::new(false),
            iop_req_posted: Cell::new(false),
            ap_quiesce_acked: Cell::new(false),
            iop_quiesce_acked: Cell::new(false),
            quiesce_bad_rx: Cell::new(false),
            session_fault: Cell::new(false),
            last_i2a_w0: Cell::new(0),
            last_a2i_w0: Cell::new(0),
            boot_deadline_ns: Cell::new(None),
            boot_timed_out: Cell::new(false),
        }
    }
    pub(super) fn arm_session_monitor(&self) {
        self.session_fault.set(false);
        self.track_session_mgmt.set(true);
    }
    pub(super) fn arm_shutdown_monitor(&self) {
        self.shutdown_monitored.set(true);
        self.track_shutdown_mgmt.set(true);
    }
    fn ok(&self) -> bool {
        if let Some(deadline) = self.boot_deadline_ns.get() {
            if TimerClock.now_ns().wrapping_sub(deadline) < (1u64 << 63) {
                self.boot_timed_out.set(true);
            }
        }
        display_mmio_faults() == self.faults && !apple_hw::serror_pending() && !self.boot_timed_out.get()
    }
    /// One read through the seam. The seam counts a failed access and reads all ones, so a
    /// fault counted while it ran is this read's only if it came back `failed`.
    fn seam_read<T: PartialEq>(&self, failed: T, access: impl FnOnce(Regs) -> T) -> T {
        let before = apple_hw::seam_faults();
        let v = access(self.regs);
        if v == failed && apple_hw::seam_faults() != before {
            DISPLAY_MMIO_FAULTS.fetch_add(1, Ordering::Relaxed);
        }
        v
    }
    /// One write through the seam; a fault counted while it ran is taken as its own.
    fn seam_write(&self, access: impl FnOnce(Regs)) {
        let before = apple_hw::seam_faults();
        access(self.regs);
        if apple_hw::seam_faults() != before {
            DISPLAY_MMIO_FAULTS.fetch_add(1, Ordering::Relaxed);
        }
    }
}
impl Mmio for DisplayRegs {
    fn r8(&self, off: u32) -> u8 { if self.ok() { self.seam_read(u8::MAX, |r| r.r8(off)) } else { u8::MAX } }
    fn r16(&self, off: u32) -> u16 { if self.ok() { self.seam_read(u16::MAX, |r| r.r16(off)) } else { u16::MAX } }
    fn r32(&self, off: u32) -> u32 {
        if self.inbox_only.get() && off == MailboxKind::AscV6.regs().i2a_control { return mailbox::CONTROL_EMPTY; }
        if self.ok() { self.seam_read(u32::MAX, |r| r.r32(off)) } else { u32::MAX }
    }
    fn r64(&self, off: u32) -> u64 {
        if !self.ok() { return u64::MAX; }
        let v = self.seam_read(u64::MAX, |r| r.r64(off));
        let regs = MailboxKind::AscV6.regs();
        if off == regs.i2a_recv0 {
            self.last_i2a_w0.set(v);
        } else if off == regs.i2a_recv1 {
            let ep = v as u8;
            let data = self.last_i2a_w0.get();
            if self.track_quiesce.get() {
                let ty = rtkit::mgmt_type(data);
                let pwr = data as u16 & rtkit::PWR_STATE_MASK;
                if self.iop_quiesce_acked.get() {
                    let allow_tail = ep == rtkit::EP_MGMT
                        && (ty == rtkit::MGMT_AP_PWR_STATE || ty == rtkit::MGMT_IOP_PWR_STATE_ACK)
                        && matches!(pwr, rtkit::PWR_OFF | rtkit::PWR_SLEEP);
                    if !allow_tail {
                        let _ = writeln!(LogWriter, "[disp] quiesce bad_rx(tail) ep={ep:#x} data={data:#018x}");
                        self.quiesce_bad_rx.set(true);
                    }
                } else if ep == rtkit::EP_CRASHLOG || ep >= rtkit::EP_APP_START {
                    let _ = writeln!(LogWriter, "[disp] quiesce bad_rx(app) ep={ep:#x} data={data:#018x}");
                    self.quiesce_bad_rx.set(true);
                } else if ep == rtkit::EP_MGMT {
                    if !self.ap_quiesce_acked.get() {
                        if self.ap_req_posted.get() && ty == rtkit::MGMT_AP_PWR_STATE && pwr == rtkit::PWR_QUIESCED {
                            self.ap_quiesce_acked.set(true);
                        } else if ty == rtkit::MGMT_AP_PWR_STATE
                            || ty == rtkit::MGMT_IOP_PWR_STATE_ACK
                            || is_disallowed_during_quiesce(data)
                        {
                            let _ = writeln!(LogWriter, "[disp] quiesce bad_rx(ap) ep={ep:#x} data={data:#018x}");
                            self.quiesce_bad_rx.set(true);
                        }
                    } else if self.iop_req_posted.get() && ty == rtkit::MGMT_IOP_PWR_STATE_ACK && pwr == rtkit::PWR_QUIESCED {
                        self.iop_quiesce_acked.set(true);
                    } else if ty == rtkit::MGMT_AP_PWR_STATE
                        || ty == rtkit::MGMT_IOP_PWR_STATE_ACK
                        || is_disallowed_during_quiesce(data)
                    {
                        let _ = writeln!(LogWriter, "[disp] quiesce bad_rx(iop) ep={ep:#x} data={data:#018x}");
                        self.quiesce_bad_rx.set(true);
                    }
                }
            } else if self.track_shutdown_mgmt.get() || self.track_session_mgmt.get() {
                if ep == rtkit::EP_CRASHLOG
                    || (ep == rtkit::EP_MGMT && (is_disallowed_during_quiesce(data) || is_benign_quiesce_mgmt(data)))
                {
                    let _ = writeln!(LogWriter, "[disp] session/shutdown bad_rx ep={ep:#x} data={data:#018x} sess={} shut={}",
                        self.track_session_mgmt.get(), self.track_shutdown_mgmt.get());
                    if self.track_session_mgmt.get() {
                        self.session_fault.set(true);
                    }
                    if self.track_shutdown_mgmt.get() {
                        self.quiesce_bad_rx.set(true);
                    }
                }
            }
        }
        v
    }
    fn w8(&self, off: u32, v: u8) { if self.ok() { self.seam_write(|r| r.w8(off, v)); } }
    fn w16(&self, off: u32, v: u16) { if self.ok() { self.seam_write(|r| r.w16(off, v)); } }
    fn w32(&self, off: u32, v: u32) { if self.ok() { self.seam_write(|r| r.w32(off, v)); } }
    fn w64(&self, off: u32, v: u64) {
        if !self.ok() { return; }
        let regs = MailboxKind::AscV6.regs();
        if self.track_quiesce.get() {
            if off == regs.a2i_send0 {
                self.last_a2i_w0.set(v);
            } else if off == regs.a2i_send1 {
                let ep = v as u8;
                let data = self.last_a2i_w0.get();
                let i2a_empty = (self.seam_read(u32::MAX, |r| r.r32(regs.i2a_control)) & mailbox::CONTROL_EMPTY) != 0;
                let a2i_room = (self.seam_read(u32::MAX, |r| r.r32(regs.a2i_control)) & mailbox::CONTROL_FULL) == 0;
                let a2i_empty = (self.seam_read(u32::MAX, |r| r.r32(regs.a2i_control)) & mailbox::CONTROL_EMPTY) != 0;
                let ty = rtkit::mgmt_type(data);
                let pwr = data as u16 & rtkit::PWR_STATE_MASK;
                if ep == rtkit::EP_MGMT && ty == rtkit::MGMT_AP_PWR_STATE && pwr == rtkit::PWR_QUIESCED {
                    if self.ap_req_posted.get() || !i2a_empty || !a2i_empty || !a2i_room {
                        self.quiesce_bad_rx.set(true);
                    }
                    self.ap_req_posted.set(true);
                } else if ep == rtkit::EP_MGMT && ty == rtkit::MGMT_IOP_PWR_STATE && pwr == rtkit::PWR_QUIESCED {
                    if !self.ap_quiesce_acked.get() || self.iop_req_posted.get() || !i2a_empty || !a2i_empty || !a2i_room {
                        self.quiesce_bad_rx.set(true);
                    }
                    self.iop_req_posted.set(true);
                } else {
                    self.quiesce_bad_rx.set(true);
                }
            }
        }
        self.seam_write(|r| r.w64(off, v));
    }
}

type Stream = LockedStream<DisplayRegs, PtRegionWindow, AppleDma, TimerClock>;
fn attach_dart(node: &DtbNode, side: usize, pt: PtRegion, log: &mut dyn Write) -> Result<Stream> {
    attach_dart_sids(node, side, pt, None, log)
}

fn attach_dart_sids(node: &DtbNode, side: usize, pt: PtRegion, sids_override: Option<&[u16]>, log: &mut dyn Write) -> Result<Stream> {
    let (name, blk) = [("dart-dcp", "dart-dcp-blk"), ("dart-disp", "dart-disp-blk")][side];
    let regs = Window::map(node.reg_by_name(name), 0x1800)?.regs;
    let count = checked(regs.read(t8110::PARAMS4))? & t8110::PARAMS4_NUM_SIDS_MASK;
    let mut sids = Vec::new();
    if let Some(over) = sids_override {
        sids.extend_from_slice(over);
        let p0 = over[0];
        let p0_root = (checked(regs.read(dart::ttbr(p0 as u8)))? >> t8110::TTBR_ADDR_FIELD_SHIFT) & 0x0fff_ffff;
        for s in (0..count.min(32) as u16).filter(|s| !over.contains(s)) {
            let (tcr, ttbr) = (checked(regs.read(dart::tcr(s as u8)))?, checked(regs.read(dart::ttbr(s as u8)))?);
            let remaps = tcr & t8110::TCR_REMAP_ENABLE != 0
                && over.contains(&(((tcr >> t8110::TCR_REMAP_SID_SHIFT) & t8110::TCR_REMAP_SID_MASK) as u16));
            let shares = ttbr & t8110::TTBR_VALID != 0
                && ((ttbr >> t8110::TTBR_ADDR_FIELD_SHIFT) & 0x0fff_ffff) == p0_root;
            if remaps || shares { sids.push(s); }
        }
    } else {
        let primary = u16::try_from(u32::from_be_bytes(cell(node, "apple,dart-sid", 2, side)?)).map_err(|_| "invalid SID")?;
        let mask = u32::from_be_bytes(cell(node, "apple,dart-sid-mask", 2, side)?);
        sids.push(primary);
        sids.extend((0..count.min(32) as u16).filter(|&sid| sid != primary && mask & (1 << sid) != 0));
    }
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

fn dart_error_regs(node: &DtbNode, side: usize) -> Result<Vec<(&'static str, Regs)>> {
    let names = if side == 0 { ["dart-dcp", "dart-dcp-blk"] } else { ["dart-disp", "dart-disp-blk"] };
    let mut out = Vec::new();
    for name in names {
        if let Some(r) = node.reg_by_name(name) {
            let Ok(win) = Window::map(Some(r), 0x200) else {
                apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
                return Err(Fault::Pinned("DART error registers unmappable; kexec disabled"));
            };
            out.push((name, win.regs));
        }
    }
    Ok(out)
}

fn dart_faults(checks: &[(&'static str, Regs)]) -> Option<(&'static str, u32)> {
    for &(name, regs) in checks {
        match regs.read(dart::ERROR) {
            Ok(0) => {}
            Ok(v) => return Some((name, v)),
            Err(_) => return Some((name, u32::MAX)),
        }
    }
    None
}

fn restore(dart: Stream, checks: &[(&'static str, Regs)], buffers: Vec<AppleDmaBuf>, log: &mut dyn Write) -> Result<()> {
    if let Some((name, err)) = dart_faults(checks) {
        let _ = writeln!(log, "[disp] DART {name} error={err:#x} before release; DMA retained");
        core::mem::forget((dart, buffers));
        return Err(Fault::Pinned("DART fault before restoration; kexec disabled"));
    }
    if let Err(e) = checked(Ok(())) {
        core::mem::forget((dart, buffers));
        return Err(e);
    }
    match dart.release() {
        Ok(mut dma) => {
            // One scanout interval at 60 Hz and then some: a fetch through the old tables
            // faults within it (§8.4). Only then are the buffers known idle.
            TimerClock.wait(25_000_000);
            if let Some((name, err)) = dart_faults(checks) {
                let _ = writeln!(log, "[disp] DART {name} error={err:#x} after release; DMA retained");
                core::mem::forget(buffers);
                apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
                return Err(Fault::Pinned("DART fault during restoration; kexec disabled"));
            }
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

/// Maps, translates and unmaps one page through `dart`, then releases it. `checks` are both
/// DARTs' error registers: no fault on either may precede freeing the page.
fn scan_test(mut dart: Stream, checks: &[(&'static str, Regs)], u: usize, log: &mut dyn Write) -> Result<()> {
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
    let Ok((iova, pa)) = test else {
        let _ = writeln!(log, "[disp] ufp={u} scan_dart self-test err={}; DMA retained", test.unwrap_err());
        core::mem::forget((dart, buffers));
        return Err(Fault::Pinned("scan DART self-test failed; DMA retained"));
    };
    if fault.is_some() || dart_faults(checks).is_some() {
        core::mem::forget((dart, buffers));
        return Err(Fault::Pinned("scan DART fault; DMA retained"));
    }
    restore(dart, checks, buffers, log)?;
    let _ = writeln!(log, "[disp] ufp={u} scan_dart self-test PASS (iova={iova:#x} pa={pa:#x})");
    Ok(())
}

struct FwDmaState {
    dart: Stream,
    buffers: Vec<AppleDmaBuf>,
    ranges: Vec<(u64, u64)>,
    alloc_count: usize,
    /// Index of the RTKit syslog ring in `buffers`.
    syslog: Option<usize>,
}

#[derive(Clone)]
struct DartBuffers(Rc<RefCell<FwDmaState>>);
impl BufferProvider for DartBuffers {
    fn alloc_buffer(&mut self, ep: u8, bytes: usize) -> core::result::Result<u64, HalError> {
        if bytes == 0 || apple_hw::serror_pending() { return Err(HalError::InvalidArg); }
        let len = bytes.checked_next_multiple_of(DART_PAGE_SIZE as usize).ok_or(HalError::InvalidArg)?;
        let mut state = self.0.borrow_mut();
        state.buffers.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
        state.ranges.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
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
        if ep == rtkit::EP_SYSLOG { state.syslog = Some(state.buffers.len() - 1); }
        let _ = writeln!(LogWriter, "[disp] fw_dart alloc ep={ep:#x} bytes={bytes} iova={iova:#x} pa={pa:#x}");
        if ep == rtkit::EP_OSLOG && iova >= 1 << 36 { let _ = writeln!(LogWriter, "[disp] OSLOG IOVA {iova:#x} exceeds 36 bits"); }
        Ok(iova)
    }
}

type Kit = Rtkit<DisplayRegs, DartBuffers, TimerClock>;
struct EndpointLink<'a> {
    kit: &'a mut Kit, ep: u8, index: Option<usize>, error: Option<RtkitError>, first: Vec<u64>,
    syslogs: Vec<u8>, mbox_empty: bool, deadline_ns: Option<u64>,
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
        if let Some(deadline) = self.deadline_ns {
            while !self.kit.mailbox().can_send() {
                if !self.kit.mailbox().mmio().ok() {
                    self.error = Some(RtkitError::Buffer(HalError::Io));
                    return Err(HalError::Io);
                }
                if TimerClock.now_ns().wrapping_sub(deadline) < (1u64 << 63) {
                    self.error = Some(RtkitError::Timeout);
                    return Err(HalError::Io);
                }
                TimerClock.wait(50_000);
            }
        }
        self.kit.send(self.ep, m).map_err(|e| { self.error = Some(e); HalError::Io })
    }
    fn recv(&mut self) -> Option<u64> {
        self.mbox_empty = false;
        let r = self.kit.mailbox().regs();
        for _ in 0..64 {
            // Drain messages queued in software before polling the hardware mailbox.
            self.kit.mailbox().mmio().inbox_only.set(true);
            let queued = self.kit.recv(self.ep);
            self.kit.mailbox().mmio().inbox_only.set(false);
            match queued {
                Ok(Some(m)) => {
                    if self.first.len() < 8 { self.first.push(m); }
                    return Some(m);
                }
                Err(e) => { self.error = Some(e); return None; }
                Ok(None) => {}
            }
            if let Some(deadline) = self.deadline_ns {
                while (self.kit.mailbox().mmio().r32(r.i2a_control) & mailbox::CONTROL_EMPTY) == 0
                    && !self.kit.mailbox().can_send()
                {
                    if !self.kit.mailbox().mmio().ok() {
                        self.error = Some(RtkitError::Buffer(HalError::Io));
                        return None;
                    }
                    if TimerClock.now_ns().wrapping_sub(deadline) < (1u64 << 63) {
                        self.error = Some(RtkitError::Timeout);
                        return None;
                    }
                    TimerClock.wait(50_000);
                }
            }
            match self.kit.poll() {
                Ok(None) => {
                    self.mbox_empty = true;
                    return None;
                }
                Ok(Some(RtkitEvent::Syslog { index })) => {
                    if self.syslogs.len() < 64 { self.syslogs.push(index); }
                }
                Ok(Some(RtkitEvent::Crashed { log_iova })) => {
                    let _ = writeln!(LogWriter, "[disp] RTKit crashed log_iova={log_iova:#x}");
                    self.error = Some(RtkitError::Crashed);
                    return None;
                }
                Ok(Some(_)) => {}
                Err(e) => { self.error = Some(e); return None; }
            }
        }
        None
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

/// Logs an endpoint's queued AFKEPV2 packets, framed as `'ipcx'` services (§6.1–6.2): service
/// names to `events`, the first packets to `packets`. Returns `(init_done, out_of_line_seen)`.
fn drain_entries(afk: &mut AfkEndpoint<EndpointLink>, u: usize, ep: u8, shown: &mut usize, events: &mut DetailLog, packets: &mut DetailLog) -> (bool, bool) {
    let mut init_done = false;
    let mut ool_seen = false;
    while let Some(qe) = afk.take_raw() {
        if dcp::decode_v2_internal(&qe.payload) == Some(dcp::AFK_V2_OP_INIT_DONE) {
            init_done = true;
            continue;
        }
        if epic::is_out_of_line(&qe.payload) {
            ool_seen = true;
            let _ = writeln!(packets, "[disp] ufp={u} ep={ep:#x} out-of-line QE ch={}", qe.channel);
        } else if let Ok(Packet::Publish { channel, token, name }) = epic::parse(&qe.payload) {
            let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} SERVICE ch={channel} token={token:#x} name=\"{}\"", ascii(&name[..name.len().min(events.left)]));
            continue;
        }
        if *shown >= 16 { continue; }
        *shown += 1;
        let v2_ch = (qe.payload.len() >= 8).then(|| u16::from_le_bytes([qe.payload[2], qe.payload[3]]));
        let head = &qe.payload[..qe.payload.len().min(48)];
        let _ = writeln!(packets, "[disp] ufp={u} ep={ep:#x} QE ch={} v2ch={v2_ch:?} ty={:#x} len={} {head:02x?} {}",
            qe.channel, qe.ty, qe.payload.len(), ascii(head));
    }
    (init_done, ool_seen)
}

fn endpoint_iomfb(u: usize, ep: u8, events: &mut DetailLog) -> core::result::Result<bool, RtkitError> {
    // ep=0x37 is the DCPLink IOMFB transport (§7), not AFK. Discovery records it passively:
    // starting it leaves DCP state that only the live pipe's full teardown clears.
    let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} DCPLink endpoint present (driven only by the live pipe)");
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

fn endpoint(kit: &mut Kit, u: usize, ep: u8, events: &mut DetailLog, packets: &mut DetailLog) -> core::result::Result<(bool, bool), RtkitError> {
    if ep == dcp::EP_DCPLINK { return endpoint_iomfb(u, ep, events).map(|ok| (ok, true)); }
    kit.start_endpoint(ep)?;
    let link = EndpointLink { kit, ep, index: None, error: None, first: Vec::new(), syslogs: Vec::new(), mbox_empty: false, deadline_ns: None };
    let mut afk = AfkEndpoint::new(link);
    afk.set_v2(true);
    let mut ready = false;
    let mut stopped = false;
    let mut shown = 0;
    let mut unknown = 0;
    let mut clean = true;
    let mut shutdown_ok = true;
    let mut kit_error = None;
    for shutdown in [false, true] {
        if shutdown && afk.shared().is_none() {
            if afk.state() != dcp::AfkState::Off {
                let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} AFK stalled before GETBUF (state={:?})", afk.state());
                clean = false;
                shutdown_ok = false;
            }
            break;
        }
        if shutdown {
            // Drain pending mailbox/ring events while shutting_down is still false and verify
            // outbound room so `0xc0` is never blocked behind an already-queued unsolicited `0xc1`.
            let pre_start = TimerClock.now_ns();
            let pre_deadline = pre_start.wrapping_add(50_000_000);
            afk.link_mut().deadline_ns = Some(pre_deadline);
            let mut pre_ok = true;
            loop {
                if TimerClock.now_ns().wrapping_sub(pre_deadline) < (1u64 << 63) {
                    let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} AFK pre-shutdown drain timed out");
                    pre_ok = false;
                    break;
                }
                if !afk.link().kit.mailbox().mmio().ok() {
                    kit_error = Some(RtkitError::Buffer(HalError::Io));
                    pre_ok = false;
                    break;
                }
                afk.link_mut().mbox_empty = false;
                let event = match afk.poll() {
                    Ok(None) if ready => afk.drain_rx(),
                    other => other,
                };
                for index in afk.link_mut().syslogs.drain(..) {
                    let _ = writeln!(packets, "[disp] ufp={u} RTKit syslog index={index}");
                }
                if let Some(e) = afk.link_mut().error.take() {
                    kit_error = Some(e);
                    pre_ok = false;
                    break;
                }
                match event {
                    Ok(None) if afk.link().mbox_empty => {
                        let mb = afk.link().kit.mailbox();
                        let i2a_empty = (mb.mmio().r32(mb.regs().i2a_control) & mailbox::CONTROL_EMPTY) != 0;
                        if mb.can_send() && i2a_empty {
                            break;
                        }
                        if !i2a_empty {
                            continue;
                        }
                        TimerClock.wait(50_000);
                    }
                    Ok(None) => {}
                    Ok(Some(AfkEvent::Unknown(m))) => {
                        if unknown < 8 { let _ = writeln!(packets, "[disp] ufp={u} ep={ep:#x} unknown={m:#018x}"); }
                        unknown += 1;
                    }
                    Ok(Some(_)) => {
                        let (_, ool) = drain_entries(&mut afk, u, ep, &mut shown, events, packets);
                        if ool {
                            clean = false;
                            shutdown_ok = false;
                            pre_ok = false;
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} pre-shutdown AFK err={e:?}");
                        if e == AfkError::Corrupt { corrupt_ring(&afk, packets); }
                        pre_ok = false;
                        break;
                    }
                }
            }
            if !pre_ok {
                afk.link_mut().deadline_ns = None;
                clean = false;
                shutdown_ok = false;
                break;
            }
        }
        let start = TimerClock.now_ns();
        let mut last = start;
        let mut init_done = false;
        let limit = if shutdown { 60_000_000 } else { 150_000_000 };
        afk.link_mut().deadline_ns = Some(start.wrapping_add(limit));
        let sent = if shutdown { afk.shutdown() } else { afk.start() };
        if let Err(e) = sent {
            if let Some(le) = afk.link_mut().error.take() {
                kit_error = Some(le);
            }
            afk.link_mut().deadline_ns = None;
            let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} AFK send shutdown={shutdown} err={e:?}");
            clean = false;
            shutdown_ok = false;
            break;
        }
        while TimerClock.now_ns().wrapping_sub(start) < limit {
            if !afk.link().kit.mailbox().mmio().ok() { kit_error = Some(RtkitError::Buffer(HalError::Io)); break; }
            afk.link_mut().mbox_empty = false;
            let event = match afk.poll() {
                Ok(None) if ready => afk.drain_rx(),
                other => other,
            };
            for index in afk.link_mut().syslogs.drain(..) {
                let _ = writeln!(packets, "[disp] ufp={u} RTKit syslog index={index}");
            }
            if let Some(e) = afk.link_mut().error.take() { kit_error = Some(e); break; }
            match event {
                Ok(None) => {
                    if !shutdown && afk.link().mbox_empty && (init_done || (ready && TimerClock.now_ns().wrapping_sub(last) >= 50_000_000)) { break; }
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
                        clean = false;
                        shutdown_ok = false;
                    }
                }
                Ok(Some(AfkEvent::Unknown(m))) => {
                    if unknown < 8 { let _ = writeln!(packets, "[disp] ufp={u} ep={ep:#x} unknown={m:#018x}"); }
                    unknown += 1;
                }
                Ok(Some(AfkEvent::Stopped)) => {
                    let (_, ool) = drain_entries(&mut afk, u, ep, &mut shown, events, packets);
                    if ool {
                        clean = false;
                        shutdown_ok = false;
                    }
                    stopped = true;
                    break;
                }
                Ok(Some(_)) => {}
                Err(e) => {
                    let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} AFK err={e:?}");
                    if e == AfkError::Corrupt { corrupt_ring(&afk, packets); }
                    clean = false;
                    shutdown_ok = false;
                    if !shutdown {
                        let (_, ool) = drain_entries(&mut afk, u, ep, &mut shown, events, packets);
                        if ool { clean = false; shutdown_ok = false; }
                        break;
                    }
                }
            }
            let (done, ool) = drain_entries(&mut afk, u, ep, &mut shown, events, packets);
            init_done |= done;
            if ool {
                clean = false;
                shutdown_ok = false;
            }
            last = TimerClock.now_ns();
        }
        afk.link_mut().deadline_ns = None;
        if shutdown {
            let status = if stopped { "Stopped" } else { "timeout" };
            let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} AFK shutdown {status}");
            clean &= stopped;
            shutdown_ok &= stopped;
        }
    }
    if !ready || unknown != 0 {
        let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} ready={ready} unknown={unknown} first={:016x?}", afk.link().first);
    }
    if let Some(e) = kit_error.or(afk.link().error) { return Err(e); }
    drop(afk);
    if let Err(e) = kit.stop_endpoint(ep) {
        let _ = writeln!(events, "[disp] ufp={u} ep={ep:#x} stop_endpoint err={e:?}");
        clean = false;
        shutdown_ok = false;
    }
    Ok((clean && ready, shutdown_ok))
}

fn boot(kit: &mut Kit, running: bool) -> core::result::Result<(), RtkitError> {
    let mb = kit.mailbox();
    mb.enable_outbox();
    mb.mmio().boot_timed_out.set(false);
    mb.mmio().boot_deadline_ns.set(Some(TimerClock.now_ns().wrapping_add(1_000_000_000)));
    let res = (|| {
        let mb = kit.mailbox();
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
    })();
    kit.mailbox().mmio().boot_deadline_ns.set(None);
    let timed_out = kit.mailbox().mmio().boot_timed_out.get();
    kit.mailbox().mmio().boot_timed_out.set(false);
    if timed_out {
        return Err(RtkitError::Timeout);
    }
    res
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

/// Checks for leftover software-queued and hardware-queued messages, runs `kit.quiesce()` while
/// verifying both power-quiesce ACKs in order without restart traffic, and drains hardware `I2A`
/// through observed empty.
fn quiesce_rtkit(kit: &mut Kit, label: &str, log: &mut dyn Write) -> (core::result::Result<(), RtkitError>, bool) {
    let mut inbox_dirty = false;
    kit.mailbox().mmio().inbox_only.set(true);
    for ep in rtkit::EP_APP_START..=u8::MAX {
        while let Ok(Some(m)) = kit.recv(ep) {
            inbox_dirty = true;
            let _ = writeln!(log, "[disp] {label}: leftover software inbox ep={ep:#x} msg={m:#018x}");
        }
    }
    kit.mailbox().mmio().inbox_only.set(false);

    let entry_running = kit.state() == BootState::Running;
    // Drain any queued hardware I2A words before issuing AP_PWR_STATE(QUIESCED) so a stale power
    // ACK cannot satisfy `quiesce_power()`. Keep session monitor active during pre-drain.
    let mut pre_hw_dirty = false;
    let mut pre_empty = false;
    let pre_deadline = TimerClock.now_ns().wrapping_add(50_000_000);
    for _ in 0..256 {
        if !kit.mailbox().mmio().ok() {
            pre_hw_dirty = true;
            break;
        }
        match kit.mailbox().recv() {
            None => {
                pre_empty = true;
                break;
            }
            Some(msg) => {
                if msg.ep == rtkit::EP_CRASHLOG
                    || msg.ep >= rtkit::EP_APP_START
                    || (msg.ep == rtkit::EP_MGMT && (is_disallowed_during_quiesce(msg.data) || is_benign_quiesce_mgmt(msg.data)))
                {
                    pre_hw_dirty = true;
                    let _ = writeln!(log, "[disp] {label}: pre-quiesce hw word ep={:#x} data={:#018x}", msg.ep, msg.data);
                }
            }
        }
        if TimerClock.now_ns().wrapping_sub(pre_deadline) < (1u64 << 63) {
            break;
        }
    }

    kit.mailbox().mmio().track_session_mgmt.set(false);
    kit.mailbox().mmio().track_shutdown_mgmt.set(false);
    if !kit.mailbox().mmio().shutdown_monitored.get() {
        kit.mailbox().mmio().quiesce_bad_rx.set(false);
    }
    let r = kit.mailbox().regs();
    let wait_a2i_empty = |kit: &Kit| -> bool {
        let deadline = TimerClock.now_ns().wrapping_add(5_000_000);
        loop {
            if !kit.mailbox().mmio().ok() { return false; }
            if (kit.mailbox().mmio().r32(r.a2i_control) & mailbox::CONTROL_EMPTY) != 0 {
                return true;
            }
            if TimerClock.now_ns().wrapping_sub(deadline) < (1u64 << 63) { return false; }
            TimerClock.wait(10_000);
        }
    };
    let pre_a2i_empty = wait_a2i_empty(kit);
    let pre_can_send = kit.mailbox().can_send();
    kit.mailbox().mmio().ap_req_posted.set(false);
    kit.mailbox().mmio().iop_req_posted.set(false);
    kit.mailbox().mmio().ap_quiesce_acked.set(false);
    kit.mailbox().mmio().iop_quiesce_acked.set(false);
    kit.mailbox().mmio().track_quiesce.set(true);
    let quiet = kit.quiesce();
    let mut drain_tail = || -> (bool, bool) {
        let mut tail_clean = true;
        let mut empty_seen = false;
        let drain_deadline = TimerClock.now_ns().wrapping_add(50_000_000);
        for _ in 0..256 {
            if !kit.mailbox().mmio().ok() {
                tail_clean = false;
                break;
            }
            match kit.mailbox().recv() {
                None => {
                    empty_seen = true;
                    break;
                }
                Some(msg) => {
                    if msg.ep != rtkit::EP_MGMT || !is_benign_quiesce_mgmt(msg.data) {
                        tail_clean = false;
                        let _ = writeln!(log, "[disp] {label}: post-quiesce tail ep={:#x} data={:#018x}", msg.ep, msg.data);
                    }
                }
            }
            if TimerClock.now_ns().wrapping_sub(drain_deadline) < (1u64 << 63) {
                break;
            }
        }
        (tail_clean, empty_seen)
    };
    let (tail_clean_1, empty_seen_1) = drain_tail();
    let a2i_drained = wait_a2i_empty(kit);
    // Keep track_quiesce armed until after A2I empties, then re-drain I2A and sample both FIFOs.
    let (tail_clean_2, empty_seen_2) = drain_tail();
    let a2i_empty_end = (kit.mailbox().mmio().r32(r.a2i_control) & mailbox::CONTROL_EMPTY) != 0;
    let i2a_empty_end = (kit.mailbox().mmio().r32(r.i2a_control) & mailbox::CONTROL_EMPTY) != 0;
    kit.mailbox().mmio().track_quiesce.set(false);
    let bad_rx = kit.mailbox().mmio().quiesce_bad_rx.get() || kit.mailbox().mmio().session_fault.get();
    let ap_posted = kit.mailbox().mmio().ap_req_posted.get();
    let iop_posted = kit.mailbox().mmio().iop_req_posted.get();
    let ap_acked = kit.mailbox().mmio().ap_quiesce_acked.get();
    let iop_acked = kit.mailbox().mmio().iop_quiesce_acked.get();
    let verified = entry_running && !inbox_dirty && !pre_hw_dirty && pre_empty && pre_a2i_empty && pre_can_send
        && !bad_rx && ap_posted && iop_posted && ap_acked && iop_acked && a2i_drained
        && a2i_empty_end && i2a_empty_end
        && tail_clean_1 && empty_seen_1 && tail_clean_2 && empty_seen_2 && kit.mailbox().mmio().ok();
    if !verified {
        let _ = writeln!(log, "[disp] {label}: quiesce fail detail run={entry_running} inb={inbox_dirty} pre=({pre_hw_dirty},{pre_empty},{pre_a2i_empty},{pre_can_send}) bad=({bad_rx},{},{}) ap=({ap_posted},{ap_acked}) iop=({iop_posted},{iop_acked}) end=({a2i_drained},{a2i_empty_end},{i2a_empty_end}) t1=({tail_clean_1},{empty_seen_1}) t2=({tail_clean_2},{empty_seen_2}) ok={}",
            kit.mailbox().mmio().quiesce_bad_rx.get(), kit.mailbox().mmio().session_fault.get(), kit.mailbox().mmio().ok());
    }
    (quiet, verified)
}

impl Probe<'_> {
    fn discover(&mut self, node: &DtbNode, u: usize, fw: PtRegion, scan: PtRegion, enum_afk: bool) -> Result<()> {
        if !node.is_compatible("iop,ascwrap-v6") { return Err("unsupported ASC".into()); }
        let scan_checks = dart_error_regs(node, 1)?;
        let fw_checks = dart_error_regs(node, 0)?;
        if let Some((name, err)) = dart_faults(&scan_checks).or_else(|| dart_faults(&fw_checks)) {
            let _ = writeln!(self.log, "[disp] ufp={u} DART {name} pre-existing error={err:#x}; kexec disabled");
            self.dma_pinned = true;
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
            return Err(Fault::Pinned("DART had pre-existing fault; kexec disabled"));
        }
        let mut all_checks = Vec::with_capacity(fw_checks.len() + scan_checks.len());
        all_checks.extend_from_slice(&fw_checks);
        all_checks.extend_from_slice(&scan_checks);
        let scan = attach_dart(node, 1, scan, self.log)?;
        scan_test(scan, &all_checks, u, self.log)?;
        let asc = Window::map(node.reg_by_name("asc"), 0xc000)?.regs;
        let running = checked(asc.read(mailbox::ASC_CPU_CONTROL))? & mailbox::ASC_CPU_CONTROL_RUN != 0;
        let dart = attach_dart(node, 0, fw, self.log)?;
        let state = Rc::new(RefCell::new(FwDmaState { dart, buffers: Vec::new(), ranges: Vec::new(), alloc_count: 0, syslog: None }));
        let control = (!running).then(|| DisplayRegs::new(asc.sub(0, 0x4000)));
        let mb = DisplayRegs::new(asc.sub(0x8000, 0x4000));
        let mut kit = Kit::new(mb, MailboxKind::AscV6, control, DartBuffers(state.clone()), TimerClock);
        apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
        let mut afk_shutdown_ok = true;
        let probe = boot(&mut kit, running).and_then(|()| {
            kit.mailbox().mmio().arm_session_monitor();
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
            kit.mailbox().mmio().arm_shutdown_monitor();
            for ep in eps.into_iter().filter(|&ep| ep >= rtkit::EP_APP_START) {
                let (ep_ok, shut_ok) = endpoint(&mut kit, u, ep, &mut events, &mut packets)?;
                self.partial |= !ep_ok;
                afk_shutdown_ok &= shut_ok;
            }
            Ok(())
        });
        let probe_ok = probe.is_ok();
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
        let (quiet, rtkit_clean) = quiesce_rtkit(&mut kit, "discovery", self.log);
        let (a2i_after, i2a_after) = {
            let mb = kit.mailbox();
            let r = mb.regs();
            (mb.mmio().r32(r.a2i_control), mb.mmio().r32(r.i2a_control))
        };
        let _ = writeln!(self.log, "[disp] ufp={u} RTKit quiesce={quiet:?} clean={rtkit_clean} allocations={} A2I={a2i_after:#x} I2A={i2a_after:#x} CPU_CTRL={:#x} CPU_STAT={:#x}",
            state.borrow().alloc_count, asc.read(mailbox::ASC_CPU_CONTROL).unwrap_or(0), asc.read(mailbox::ASC_CPU_STATUS).unwrap_or(0));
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
        let dart_fault = state.borrow().dart.error_status();
        if let Some(f) = dart_fault {
            self.partial = true;
            let _ = writeln!(self.log, "[disp] ufp={u} fw_dart fault={f:x?}");
        }
        if !probe_ok || !afk_shutdown_ok || !rtkit_clean || dart_fault.is_some() || quiet.is_err() {
            core::mem::forget(state);
            return Err(Fault::Pinned("DCP quiesce unconfirmed; kexec disabled"));
        }
        drop(kit);
        let state = Rc::try_unwrap(state).map_err(|live| {
            core::mem::forget(live);
            Fault::Pinned("DCP DMA still referenced")
        })?.into_inner();
        if let Err(e) = restore(state.dart, &all_checks, state.buffers, self.log) {
            self.dma_pinned = true;
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_DCP);
            return Err(e);
        }
        let _ = writeln!(self.log, "[disp] ufp={u} quiesced & DART snapshot restored");
        Ok(())
    }
}
