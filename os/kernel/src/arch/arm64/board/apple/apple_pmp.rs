//! Clean-room bare-metal Apple Silicon `PMP` (Performance Management Processor) RTKit bring-up
//! and safe `VENC-AVE-VMAX` / `MSR-SOC-VMAX` DVFS voter (`docs/hw-specs/apple-m4-ave-avd.md` §9.17).
//!
//! Strictly enforces the `t8132` hardware safety invariants before asserting `CPU_RUN`:
//! 1. Powers on `ps_gfx` (`AGX`, `0x3_8070_0250`) and refuses to start PMP if `ps_gfx` fails;
//! 2. Pre-writes steady-state `SOC-DEV-PS-REQ` (`0x6fff_8090 | AVE | MSR`) to `0x3_803d_0c40`;
//! 3. Patches PMP SRAM bootargs TLVs (`'BDID'`, `'DVID'`) via aligned MMIO writes + `dsb sy`;
//! 4. Never writes `PMGRCLKGEN_SOC_TOP` PLLs directly — all voltage/clock stepping is owned by PMP.
use super::super::{apple_cpu_dvfs::service_policy::{RailBank, RailId}, timer};
use super::apple_dma::{AppleDma, AppleDmaBuf};
use super::apple_hw::{self, Regs, TimerClock};
use alloc::{collections::BTreeMap, format, rc::Rc, string::String, vec, vec::Vec};
use apple_dart::{layout::t8110, Dart, DartGen, IoProt, LockedStream, PtWindow};
use apple_rtkit::{
    mailbox::{Mailbox, MailboxKind, MboxMsg, ASC_CPU_CONTROL, ASC_CPU_CONTROL_RUN},
    rtkit::{
        buffer_msg, epmap_reply, hello_reply, mgmt_type, oslog_msg, pwr_state, startep,
        BUFFER_IOVA_MASK, BUFFER_PAGE, BUFFER_REQUEST, BUFFER_SIZE_MASK, BUFFER_SIZE_SHIFT,
        EPMAP_BASE_MASK, EPMAP_BASE_SHIFT, EPMAP_LAST, EP_CRASHLOG, EP_IOREPORT, EP_MGMT,
        EP_OSLOG, EP_SYSLOG, IOREPORT_UNKNOWN1, IOREPORT_UNKNOWN2, MGMT_AP_PWR_STATE, MGMT_EPMAP,
        MGMT_HELLO, MGMT_IOP_PWR_STATE, MGMT_IOP_PWR_STATE_ACK, OSLOG_ACK, OSLOG_INIT,
        OSLOG_IOVA_MASK, OSLOG_SIZE_MASK, OSLOG_SIZE_SHIFT, OSLOG_TYPE_SHIFT, PWR_INIT, PWR_ON,
        PWR_STATE_MASK, SYSLOG_INIT, SYSLOG_LOG, VERSION_MAX, VERSION_MIN,
    },
};
use core::cell::RefCell;
use core::fmt::Write;
use makepad_os_apple_core::apple_adt::{AdtMediaDart, AdtPmp, AdtView};
use makepad_os_apple_core::apple_dart::IovaAllocator;
use makepad_os_apple_core::apple_pmgr::{power_on_chain, set_fpag_clock_protect, PmgrBus};
use makepad_os_core::arm64::PteFlags;
use makepad_os_apple_core::apple_pmp::{
    patch_pmp_bootargs_slice, pmc_ap_vote_word, pmp_app_reply, pmp_dvfs_read_off,
    pmp_dvfs_write_off, pmp_t8132_monitor_override, PmpAppReq, PMC_AP_VOTER_PA_T8132,
    PMC_LTR_VAL_PA_T8132, PMC_RAIL_STATE_PA_T8132, PMP_ADVERTISE_DONE_VAL_T8132,
    PMP_ASC_MAILBOX_OFF, PMP_DCS_MAX, PMP_DVFS_SLOT_AVE, PMP_DVFS_SLOT_MSR, PMP_EP_APP,
    PMP_EVENT_CFG_BASE_T8132, PMP_PERF_VOVD, PMP_PS_BIT_AGX, PMP_PS_BIT_AVE, PMP_PS_BIT_MSR,
    PMP_PS_GFX_PA_T8132, PMP_PTD_BANK_SIZE, PMP_PTD_DVFS_DCS_READ_OFF, PMP_PTD_DVFS_DISP_READ_OFF,
    PMP_PTD_DVFS_SOC_READ_OFF, PMP_PTD_PS_ACK_READ_OFF, PMP_PTD_PS_REQ_WRITE_OFF,
    PMP_PTD_READ_BASE_T8132, PMP_PTD_STATUS_READ_OFF, PMP_SRAM_BOOTARGS_LEN_HDR,
    PMP_SRAM_BOOTARGS_OFF_HDR, PMP_STATUS_READY, PMP_STEADY_PS_REQ_T8132, PMP_VOTE_DROP,
    PMP_VOTE_VMAX_DCS5,
};
use makepad_os_core::drv::{DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;

macro_rules! plog {
    ($($arg:tt)*) => {{ let _ = writeln!(apple_hw::LogWriter, $($arg)*); }};
}

const PAGE_16K: usize = 16384;
const ACK_TIMEOUT_NS: u64 = 500_000_000;
/// Longest wait for the PMC to acknowledge an `AP` vote (`§9.17.4`).
const AP_ACK_TIMEOUT_NS: u64 = 200_000_000;
/// Inbound messages one `service_mbox` call answers before returning to its caller.
const MBOX_SERVICE_BATCH: usize = 32;
const EP_SYSTEM7: u8 = 7;
const SYSTEM7_BUF_REPLY_TYPE: u64 = 5;
const PMP_SYSTEM_ENDPOINTS: [u8; 6] = [EP_CRASHLOG, EP_SYSLOG, 3, EP_IOREPORT, EP_SYSTEM7, EP_OSLOG];

const DMA_OWNER_PMP: u32 = 1 << 6;
#[cfg(feature = "video-selftest")]
const _: () = assert!(DMA_OWNER_PMP == apple_hw::DMA_OWNER_PMP);

/// Live `DVFS-STATE` + `SOC-DEV-DVFS` readback snapshot from `PMS_PTS_PTD` (`0x3_803c_0000`)
/// and live hardware `PMC_DVFM_IF` rail states (`0x3_828a_a000/4/8`). The rail words are raw:
/// [`RailBank`] says what they prove. The vote readbacks and the `AP` voter are the votes' truth.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PmpDvfsSnapshot {
    pub pmp_status: u64,
    pub dcs_state: u64,
    pub soc_state: u64,
    pub disp_state: u64,
    pub pmc_dcs: u32,
    pub pmc_soc: u32,
    pub pmc_disp: u32,
    pub ave_vote_rb: u64,
    pub msr_vote_rb: u64,
    /// PMP's hardware timestamps on its `DCS` and `SOC` records.
    pub dcs_stamp: u64,
    pub soc_stamp: u64,
    /// The `AP` PMC voter word and whether the PMC has yet to acknowledge it.
    pub ap_vote_rb: u32,
    pub ap_pending: bool,
}

/// Single-page `PtWindow` over iBoot's locked 2-level `dart-pmp` L1 root page table (`0x103_fff3_c000`).
struct PmpPtWindow {
    root_pa: u64,
    regs: Regs,
}

impl PtWindow for PmpPtWindow {
    fn contains(&self, pa: u64) -> bool {
        pa == self.root_pa
    }
    fn r64(&self, pa: u64) -> Option<u64> {
        let off = pa.checked_sub(self.root_pa)?;
        if off.checked_add(8)? > PAGE_16K as u64 {
            return None;
        }
        self.regs.read64(off as u32).ok()
    }
    fn w64(&mut self, pa: u64, v: u64) -> Option<()> {
        let off = pa.checked_sub(self.root_pa)?;
        if off.checked_add(8)? > PAGE_16K as u64 {
            return None;
        }
        self.regs.write64(off as u32, v).ok()
    }
}

enum PmpDartBackend {
    Unlocked(Dart<Regs, AppleDma, TimerClock>),
    Locked {
        stream: Option<LockedStream<Regs, PmpPtWindow, AppleDma, TimerClock>>,
        trad0: Regs,
    },
}

/// Shared `dart-pmp` `SID 0` allocator + IOVA->DMA lookup used by both RTKit system endpoints and
/// PMP application endpoint `0x20` (`MALLOC`/`FREE`/`SET_BUF`/`REGISTER_IOREG`).
struct PmpDartPool {
    backend: PmpDartBackend,
    quarantined: bool,
    main_alloc: IovaAllocator,
    /// Low 36-bit IOVA window used strictly if PMP requests an `EP_OSLOG` buffer (`OSLOG_IOVA_MASK`).
    oslog_alloc: IovaAllocator,
    bufs: BTreeMap<u64, AppleDmaBuf>,
}

impl PmpDartPool {
    fn open(desc: &AdtMediaDart, chip: u16) -> Result<Self, String> {
        let trad0_reg = desc.trads[0].ok_or("dart-pmp missing TRAD[0]")?;
        let map_len = trad0_reg.size.min(0x4000).max(0x2000) as u32;
        let trad0 = Regs::map(trad0_reg.base, map_len)
            .map_err(|e| format!("map dart-pmp {:#x}: {e}", trad0_reg.base))?;
        let p1 = trad0.r32(apple_dart::layout::PARAMS1);
        let cfg = trad0.r32(t8110::CONFIG);
        let tcr0 = trad0.r32(DartGen::T8110.tcr(0));
        let ttbr0 = trad0.r32(DartGen::T8110.ttbr(0));
        plog!("[pmp] dart-pmp regs: PARAMS1={p1:#x} CONFIG={cfg:#x} TCR0={tcr0:#x} TTBR0={ttbr0:#x}");

        if (cfg & t8110::CONFIG_LOCK) != 0 {
            if (tcr0 & t8110::TCR_3LEVEL) != 0 {
                return Err(format!("dart-pmp locked 3-level unsupported (TCR0={tcr0:#x})"));
            }
            let root_pa = u64::from((ttbr0 >> t8110::TTBR_ADDR_FIELD_SHIFT) & 0x0fff_ffff)
                << t8110::TTBR_ADDR_SHIFT;
            let count = (trad0.r32(t8110::PARAMS4) & t8110::PARAMS4_NUM_SIDS_MASK).min(64) as u16;
            let primary_root = (ttbr0 >> t8110::TTBR_ADDR_FIELD_SHIFT) & 0x0fff_ffff;
            let mut sids = vec![0u16];
            for s in 1..count {
                let (tcr, ttbr) = (trad0.r32(DartGen::T8110.tcr(s)), trad0.r32(DartGen::T8110.ttbr(s)));
                let remaps = (tcr & t8110::TCR_REMAP_ENABLE) != 0
                    && ((tcr >> t8110::TCR_REMAP_SID_SHIFT) & t8110::TCR_REMAP_SID_MASK) == 0;
                let shares = (ttbr & t8110::TTBR_VALID) != 0
                    && ((ttbr >> t8110::TTBR_ADDR_FIELD_SHIFT) & 0x0fff_ffff) == primary_root;
                if remaps || shares {
                    sids.push(s);
                }
            }
            let pt_regs = Regs::map_flags(root_pa, PAGE_16K as u32, PteFlags::NormalNcDma)
                .map_err(|e| format!("map dart-pmp L1 root {root_pa:#x}: {e}"))?;
            let max_2lvl = 1u64 << 36;
            let vm_base = if desc.vm_base != 0 && desc.vm_base < max_2lvl {
                desc.vm_base
            } else {
                0x0000_2000_0000
            };
            let vm_size = (max_2lvl - vm_base).min(if desc.vm_size != 0 && desc.vm_size <= max_2lvl {
                desc.vm_size
            } else {
                0x000e_0000_0000
            });
            let ram_base = 0x100_0000_0000u64;
            let stream = LockedStream::attach(
                vec![trad0],
                PmpPtWindow { root_pa, regs: pt_regs },
                AppleDma,
                TimerClock,
                &sids,
                vm_base,
                vm_size,
                (ram_base, root_pa.saturating_sub(ram_base)),
            )
            .map_err(|e| format!("dart-pmp LockedStream::attach(root={root_pa:#x} sids={sids:?}): {e:?}"))?;
            const PMP_IOVA_WINDOW: u64 = 64 * 1024 * 1024; // 2 unused 32 MiB slots (< 36-bit!)
            let win_base = stream
                .alloc_iova(PMP_IOVA_WINDOW)
                .ok_or("dart-pmp LockedStream has no free 64 MiB window")?;
            plog!(
                "[pmp] dart-pmp LockedStream OK: root={root_pa:#x} levels={} fw_slots={} sids={:?} win={win_base:#x}+64M",
                stream.levels(),
                stream.firmware_slot_count(),
                stream.sids(),
            );
            return Ok(Self {
                backend: PmpDartBackend::Locked { stream: Some(stream), trad0 },
                quarantined: false,
                main_alloc: IovaAllocator::new(win_base, 48 * 1024 * 1024),
                oslog_alloc: IovaAllocator::new(win_base + 48 * 1024 * 1024, 16 * 1024 * 1024),
                bufs: BTreeMap::new(),
            });
        }

        // Apply ADT `dart-tunables-instance-0` (`144` B on `t8132`) before `Dart::new`.
        for t in &desc.tunables_inst0[..usize::from(desc.tunables_inst0_len)] {
            if let Ok(cur) = trad0.read(t.offset) {
                let _ = trad0.write(t.offset, (cur & !t.mask) | t.value);
            }
        }
        let gen = match chip {
            0x8103 => DartGen::T8020,
            0x6000..=0x6002 => DartGen::T6000,
            _ => DartGen::T8110,
        };
        let mut dart = Dart::new(trad0, AppleDma, TimerClock, gen)
            .map_err(|e| format!("dart-pmp Dart::new: {e:?}"))?;
        dart.enable_translation(0)
            .map_err(|e| format!("dart-pmp enable SID 0: {e:?}"))?;
        for sid in 0u16..32 {
            if (desc.bypass_mask & (1u32 << sid)) != 0 {
                dart.set_bypass(sid)
                    .map_err(|e| format!("dart-pmp bypass SID {sid}: {e:?}"))?;
            }
        }
        dart.invalidate_all().map_err(|e| format!("dart-pmp initial flush: {e:?}"))?;
        let vm_base = if desc.vm_base != 0 { desc.vm_base } else { 0x100_0000_0000 };
        let vm_size = if desc.vm_size != 0 { desc.vm_size } else { 0x10_0000_0000 };
        Ok(Self {
            backend: PmpDartBackend::Unlocked(dart),
            quarantined: false,
            main_alloc: IovaAllocator::new(vm_base, vm_size),
            oslog_alloc: IovaAllocator::new(0x0000_1000_0000, 0x0000_1000_0000),
            bufs: BTreeMap::new(),
        })
    }

    fn alloc_and_map(&mut self, bytes: usize, low36: bool) -> Result<u64, HalError> {
        if self.quarantined {
            return Err(HalError::Io);
        }
        let len = bytes.max(1).next_multiple_of(PAGE_16K);
        let mut dma = AppleDma;
        let buf = dma.alloc(len, false)?;
        let alloc = if low36 { &mut self.oslog_alloc } else { &mut self.main_alloc };
        let iova = match alloc.alloc(buf.len()) {
            Ok(v) => v,
            Err(_) => {
                dma.free(buf);
                return Err(HalError::OutOfMemory);
            }
        };
        let map_res = match &mut self.backend {
            PmpDartBackend::Unlocked(dart) => {
                dart.map_iova(0, iova, buf.bus(), buf.len() as u64, IoProt::RW)
                    .and_then(|()| dart.invalidate_all())
            }
            PmpDartBackend::Locked { stream, .. } => stream
                .as_mut()
                .ok_or(HalError::Io)?
                .map(iova, buf.bus(), buf.len() as u64, IoProt::RW),
        };
        if let Err(e) = map_res {
            if e == HalError::Io {
                // Publication may have reached PMP. Keep the frames with the pinned pool.
                self.quarantined = true;
                self.bufs.insert(iova, buf);
            } else {
                dma.free(buf);
            }
            return Err(e);
        }
        self.bufs.insert(iova, buf);
        Ok(iova)
    }

    fn free_iova(&mut self, iova: u64) -> Result<(), HalError> {
        if self.quarantined {
            return Err(HalError::Io);
        }
        let Some(buf) = self.bufs.get(&iova) else { return Ok(()) };
        let len = buf.len() as u64;
        // A failed unmap forbids further publication and reuse.
        self.quarantined = true;
        match &mut self.backend {
            PmpDartBackend::Unlocked(dart) => {
                dart.unmap_iova(0, iova, len)?;
                dart.invalidate_all()?;
            }
            PmpDartBackend::Locked { stream, .. } => {
                stream.as_mut().ok_or(HalError::Io)?.unmap(iova, len)?;
            }
        }
        self.quarantined = false;
        if let Some(buf) = self.bufs.remove(&iova) {
            AppleDma.free(buf);
        }
        Ok(())
    }

    fn read_iova(&self, iova: u64, dst: &mut [u8]) -> bool {
        let Some((&base, buf)) = self.bufs.range(..=iova).next_back() else {
            return false;
        };
        let off = (iova - base) as usize;
        if off.checked_add(dst.len()).is_none_or(|end| end > buf.len()) {
            return false;
        }
        buf.read(off, dst);
        true
    }

    fn write_iova(&self, iova: u64, src: &[u8]) -> bool {
        let Some((&base, buf)) = self.bufs.range(..=iova).next_back() else {
            return false;
        };
        let off = (iova - base) as usize;
        if off.checked_add(src.len()).is_none_or(|end| end > buf.len()) {
            return false;
        }
        buf.write(off, src);
        true
    }

    fn take_fault(&self) -> Option<apple_dart::DartFault> {
        let (gen, mmio) = match &self.backend {
            PmpDartBackend::Unlocked(dart) => (dart.gen(), dart.mmio()),
            PmpDartBackend::Locked { trad0, .. } => (DartGen::T8110, trad0),
        };
        let (st_reg, lo_reg, hi_reg) = gen.error_regs();
        let st = mmio.r32(st_reg);
        let iova = u64::from(mmio.r32(lo_reg)) | (u64::from(mmio.r32(hi_reg)) << 32);
        let fault = apple_dart::dart::decode_fault(gen, st, iova);
        if fault.is_some() {
            mmio.w32(st_reg, st);
        }
        fault
    }

    /// Pins all live DMA buffers permanently when PMP (`no-shutdown`) cannot be quiesced,
    /// guaranteeing PMP never DMAs into recycled heap frames.
    fn pin_all_forever(&mut self) {
        if let PmpDartBackend::Locked { stream, .. } = &mut self.backend {
            if let Some(s) = stream.take() {
                core::mem::forget(s);
            }
        }
        for buf in core::mem::take(&mut self.bufs).into_values() {
            core::mem::forget(buf);
        }
    }
}

/// Ensures `ps_gfx` (`0x3_8070_0250`) is powered on (`(r32 & 0xf0) == 0xf0`) before starting PMP.
fn ensure_ps_gfx_powered() -> Result<(u32, u32), String> {
    let ps_gfx = Regs::map(PMP_PS_GFX_PA_T8132, 4).map_err(|e| format!("map ps_gfx: {e}"))?;
    let before = ps_gfx.r32(0);
    if (before & 0xf0) != 0xf0 {
        ps_gfx.w32(0, (before & !0x1000_030f) | 0xf);
        let start = timer::monotonic_ns();
        while (ps_gfx.r32(0) & 0xf0) != 0xf0 {
            if timer::monotonic_ns().saturating_sub(start) >= 20_000_000 {
                return Err(format!("ps_gfx timeout: before={before:#x} now={:#x}", ps_gfx.r32(0)));
            }
            timer::delay_us(100);
        }
    }
    let after = ps_gfx.r32(0);
    Ok((before, after))
}

/// Patches PMP SRAM bootargs TLVs (`'BDID'`, `'DVID'`) using aligned 32-bit MMIO reads/writes.
fn patch_sram_bootargs(desc: &AdtPmp) -> Result<(), String> {
    let sram_reg = desc.sram_reg.ok_or("PMP missing sram reg[2]")?;
    let sram = Regs::map(sram_reg.base, sram_reg.size as u32)
        .map_err(|e| format!("map PMP SRAM {:#x}: {e}", sram_reg.base))?;
    let tlv_off = sram.r32(PMP_SRAM_BOOTARGS_OFF_HDR as u32);
    let tlv_len = sram.r32(PMP_SRAM_BOOTARGS_LEN_HDR as u32);
    if tlv_len == 0
        || (tlv_off & 3) != 0
        || u64::from(tlv_off).saturating_add(u64::from(tlv_len)) > sram_reg.size
    {
        return Err(format!("invalid PMP SRAM bootargs header off={tlv_off:#x} len={tlv_len:#x}"));
    }
    let aligned_len = (tlv_len as usize).next_multiple_of(4);
    let mut buf = vec![0u8; aligned_len];
    for word_idx in 0..(aligned_len / 4) {
        let w = sram.r32(tlv_off + (word_idx as u32) * 4);
        buf[word_idx * 4..word_idx * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    let patch = patch_pmp_bootargs_slice(&mut buf[..tlv_len as usize], tlv_off, desc.board_id, desc.dram_vendor_id);
    for word_idx in 0..(aligned_len / 4) {
        let w = u32::from_le_bytes([
            buf[word_idx * 4],
            buf[word_idx * 4 + 1],
            buf[word_idx * 4 + 2],
            buf[word_idx * 4 + 3],
        ]);
        sram.w32(tlv_off + (word_idx as u32) * 4, w);
    }
    // SAFETY: order SRAM MMIO writes before releasing PMP ASC CPU_RUN.
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
    plog!(
        "[pmp] SRAM bootargs patched: off={:#x} len={:#x} entries={} bdid={} ({:#x}) dvid={} ({:#x}) dcap_len={}",
        patch.tlv_off,
        patch.tlv_len,
        patch.entries_seen,
        patch.patched_bdid,
        desc.board_id,
        patch.patched_dvid,
        desc.dram_vendor_id,
        patch.saw_dcap_len,
    );
    Ok(())
}

/// Live bare-metal `PMP` controller capable of safely voting `VENC-AVE-VMAX` + `MSR-SOC-VMAX`.
pub struct ApplePmp {
    ptd_read: Regs,
    ptd_write: Regs,
    pmc_rail_state: Regs,
    pmc_ap_voter: Regs,
    ps_req_shadow: u64,
    mbox: Option<Mailbox<Regs>>,
    pool: Option<Rc<RefCell<PmpDartPool>>>,
    endpoints: [u32; 8],
    rtkit_ver: u16,
    iop_power: u16,
    ap_power: u16,
    ap_pwr_sent: bool,
    ep20_started: bool,
    crashlog_iova: u64,
    value_buf_iova: u64,
    ioreg_sizes: BTreeMap<u16, u32>,
    video_boosted: bool,
    ap_pmc_voted: bool,
    /// When the `AP` vote was withdrawn, until the PMC acknowledges that.
    ap_release_ns: Option<u64>,
    /// A release whose readbacks the next `log_released` prints.
    release_unlogged: bool,
    ptd_rails: RailBank,
    pmc_rails: RailBank,
    /// Kept across service calls: unhandled messages are logged a bounded number of times.
    stats: PmpRtkitStats,
}

#[derive(Default)]
struct PmpRtkitStats {
    mgmt: u32,
    bufs: u32,
    ep4_echo: u32,
    ep7_echo: u32,
    sys: u32,
    app: u32,
    unhandled: u32,
    unhandled_log: Vec<(u8, u64)>,
}

impl ApplePmp {
    /// Safely brings up `PMP` RTKit (`§9.17`) — or attaches if PMP is already running — enforcing
    /// `ps_gfx` power-on and steady-state `SOC-DEV-PS-REQ` pre-vote before asserting `CPU_RUN`.
    pub fn boot_from_adt(adt: &AdtView<'_>, chip: u16, pmgr: &impl PmgrBus) -> Result<Self, String> {
        let desc = adt
            .pmp()
            .map_err(|e| format!("ADT pmp parse: {e:?}"))?
            .ok_or("missing /arm-io/pmp in ADT")?;
        if !desc.preloaded_fw {
            return Err(String::from("PMP firmware is not pre-loaded by iBoot"));
        }
        let asc_reg = desc.asc_reg.ok_or("PMP missing asc reg[0]")?;
        let ptd_write_reg = desc.ptd_write_reg.ok_or("PMP missing ptd write reg[3]")?;
        let dart_desc = desc.dart.ok_or("PMP missing dart-pmp in ADT")?;

        // 1. Safety invariant #1: `ps_gfx` MUST be powered on BEFORE starting PMP CPU.
        let (gfx_before, gfx_after) = ensure_ps_gfx_powered()?;
        plog!("[pmp] ps_gfx verified ON: {gfx_before:#x} -> {gfx_after:#x}");

        // 2. Power PMP PMGR chain (`ps_pmp`, `ps_pms_sram`) and enable `dart-pmp` `FPAG` slice.
        power_on_chain(pmgr, &TimerClock, &desc.pmgr_chain[..usize::from(desc.pmgr_chain_len)])
            .map_err(|e| format!("PMP PMGR power-on: {e:?}"))?;
        if let Some(fpag) = dart_desc.fpag_reg {
            for &slice in &dart_desc.fpag_slices[..usize::from(dart_desc.fpag_slice_count)] {
                set_fpag_clock_protect(pmgr, fpag.base, slice, true)
                    .map_err(|e| format!("dart-pmp FPAG slice {slice}: {e:?}"))?;
            }
        }

        let ptd_read = Regs::map(PMP_PTD_READ_BASE_T8132, PMP_PTD_BANK_SIZE)
            .map_err(|e| format!("map PTD read: {e}"))?;
        let ptd_write = Regs::map(ptd_write_reg.base, ptd_write_reg.size.max(0x4000) as u32)
            .map_err(|e| format!("map PTD write: {e}"))?;
        let pmc_rail_state = Regs::map(PMC_RAIL_STATE_PA_T8132, 0x4000)
            .map_err(|e| format!("map PMC rail state: {e}"))?;
        let pmc_ap_voter = Regs::map(PMC_AP_VOTER_PA_T8132, 0x4000)
            .map_err(|e| format!("map PMC AP voter: {e}"))?;

        let status_now = ptd_read.r64(PMP_PTD_STATUS_READ_OFF);
        let ps_req_init = PMP_STEADY_PS_REQ_T8132 | (1u64 << PMP_PS_BIT_AVE) | (1u64 << PMP_PS_BIT_MSR);
        if (status_now & PMP_STATUS_READY) != 0 {
            plog!("[pmp] PMP already running (status={status_now:#x}); attaching directly");
            let pmp = Self {
                ptd_read,
                ptd_write,
                pmc_rail_state,
                pmc_ap_voter,
                ps_req_shadow: ps_req_init,
                mbox: None,
                pool: None,
                endpoints: [0; 8],
                rtkit_ver: 0,
                iop_power: 0,
                ap_power: 0,
                ap_pwr_sent: false,
                ep20_started: false,
                crashlog_iova: 0,
                value_buf_iova: 0,
                ioreg_sizes: BTreeMap::new(),
                video_boosted: false,
                ap_pmc_voted: false,
                ap_release_ns: None,
                release_unlogged: false,
                ptd_rails: RailBank::default(),
                pmc_rails: RailBank::default(),
                stats: PmpRtkitStats::default(),
            };
            pmp.ptd_write.w64(PMP_PTD_PS_REQ_WRITE_OFF, ps_req_init);
            return Ok(pmp);
        }

        // 3. Configure `dart-pmp` (`SID 0` translating + `bypass-12/13`).
        let pool = Rc::new(RefCell::new(PmpDartPool::open(&dart_desc, chip)?));

        // 4. Safety invariant #2: Pre-write steady-state `SOC-DEV-PS-REQ` BEFORE `CPU_RUN`.
        ptd_write.w64(PMP_PTD_PS_REQ_WRITE_OFF, ps_req_init);

        // 5. Patch PMP SRAM bootargs (`'BDID'`, `'DVID'`).
        patch_sram_bootargs(&desc)?;

        // 6. Start PMP ASCv6 CPU & run exact `§9.17.3` RTKit v12 handshake (`PWR_INIT = 0x220`,
        //    `EP 4` `0x8`/`0xc` echo, `EP 7` `STARTEP(7)` + `type = 5` buffer reply + `0x8`/`0xc` echo).
        let asc = Regs::map(asc_reg.base, 0x1_0000).map_err(|e| format!("map PMP ASC: {e}"))?;
        let asc_ctrl = asc.sub(0, 0x4000);
        let mbox_regs = asc.sub(PMP_ASC_MAILBOX_OFF as u32, 0x4000);
        let cpu_ctrl_before = asc_ctrl.r32(ASC_CPU_CONTROL);
        if (cpu_ctrl_before & ASC_CPU_CONTROL_RUN) != 0 {
            return Err(format!(
                "PMP CPU already running ({cpu_ctrl_before:#x}) but PMP-STATUS={status_now:#x}"
            ));
        }
        let mbox = Mailbox::new(mbox_regs, MailboxKind::AscV6);
        mbox.enable_outbox();

        // Mark PMP DMA owner before releasing CPU so kexec never reclaims live PMP buffers.
        apple_hw::mark_dma_owner(DMA_OWNER_PMP);

        let t0 = timer::monotonic_ns();
        asc_ctrl.w32(ASC_CPU_CONTROL, cpu_ctrl_before | ASC_CPU_CONTROL_RUN);

        let mut pmp = Self {
            ptd_read,
            ptd_write,
            pmc_rail_state,
            pmc_ap_voter,
            ps_req_shadow: ps_req_init,
            mbox: Some(mbox),
            pool: Some(pool),
            endpoints: [0; 8],
            rtkit_ver: 0,
            iop_power: 0,
            ap_power: 0,
            ap_pwr_sent: false,
            ep20_started: false,
            crashlog_iova: 0,
            value_buf_iova: 0,
            ioreg_sizes: BTreeMap::new(),
            video_boosted: false,
            ap_pmc_voted: false,
            ap_release_ns: None,
            release_unlogged: false,
            ptd_rails: RailBank::default(),
            pmc_rails: RailBank::default(),
            stats: PmpRtkitStats::default(),
        };

        // Step 3a (`§9.17.3`): immediately send `SET_IOP_PWR_STATE(0x220 = PWR_INIT)`.
        pmp.post_raw(EP_MGMT, pwr_state(MGMT_IOP_PWR_STATE, PWR_INIT))?;

        // 7. Run exact `t8132` PMP RTKit v12 handshake + `ep = 0x20` property bootstrap until `READY`.
        pmp.boot_and_bootstrap_ep20(adt, &asc_ctrl, t0)?;

        // 8. Run `t8132` post-ready `PMC_DVFM_IF` voter enable + LTR + AGX ACK (`§9.17.3` step 5).
        pmp.run_t8132_event_config_finalization(adt)?;

        let snap = pmp.read_dvfs_state();
        let total_us = timer::monotonic_ns().saturating_sub(t0) / 1000;
        plog!(
            "[pmp] PMP READY in {total_us}us: status={:#x} ptd=(dcs={} soc={} disp={}) pmc=(dcs={} soc={} disp={}) ave_rb={:#x} msr_rb={:#x} dart_fault={:?}",
            snap.pmp_status,
            snap.dcs_state,
            snap.soc_state,
            snap.disp_state,
            snap.pmc_dcs,
            snap.pmc_soc,
            snap.pmc_disp,
            snap.ave_vote_rb,
            snap.msr_vote_rb,
            pmp.take_dart_fault(),
        );
        Ok(pmp)
    }

    fn has_endpoint(&self, ep: u8) -> bool {
        (self.endpoints[ep as usize / 32] & (1u32 << (ep % 32))) != 0
    }

    fn post_raw(&mut self, ep: u8, data: u64) -> Result<(), String> {
        let mbox = self.mbox.as_ref().ok_or("missing PMP mailbox")?;
        let start = timer::monotonic_ns();
        while !mbox.try_send(MboxMsg::new(ep, data)) {
            if timer::monotonic_ns().saturating_sub(start) >= ACK_TIMEOUT_NS {
                return Err(format!("PMP mailbox full sending ep={ep:#x} data={data:#x}"));
            }
            timer::delay_us(10);
        }
        Ok(())
    }

    fn alloc_rtkit_buf(&self, ep: u8, bytes: usize) -> Result<u64, String> {
        let pool = self.pool.as_ref().ok_or("missing PMP DART pool")?;
        let iova = pool
            .borrow_mut()
            .alloc_and_map(bytes, ep == EP_OSLOG)
            .map_err(|e| format!("PMP alloc ep={ep:#x} bytes={bytes:#x}: {e:?}"))?;
        plog!("[pmp] RTKit alloc ep={ep:#x} bytes={bytes:#x} -> iova={iova:#x}");
        Ok(iova)
    }

    fn dump_crashlog_ascii(&self, iova: u64) -> String {
        if iova == 0 {
            return String::new();
        }
        let Some(pool) = self.pool.as_ref() else {
            return String::new();
        };
        let mut raw = [0u8; 512];
        if !pool.borrow().read_iova(iova, &mut raw) {
            return String::from("<unreadable>");
        }
        let mut out = String::new();
        for &b in &raw {
            if b.is_ascii_graphic() || b == b' ' {
                out.push(b as char);
            } else if b == b'\n' || b == b'\r' {
                out.push('|');
            }
        }
        out
    }

    /// Processes a single incoming PMP mailbox message covering `EP 0` (`MGMT`), `EP 1` (`CRASHLOG`),
    /// `EP 2` (`SYSLOG`), `EP 4` (`IOREPORT` with BOTH `0x8` & `0xc` echo), `EP 7` (`SYSTEM7` with
    /// `type = 5` buffer reply + `0x8` & `0xc` echo), `EP 8` (`OSLOG`), and `EP 0x20` (`PMP_EP_APP`).
    /// Returns `Ok(Some(true))` when `EP 0x20` `ADVERTISE_DONE` (`0x36`) is serviced.
    fn pump_mbox_once(
        &mut self,
        adt: Option<&AdtView<'_>>,
        ep20_counts: &mut [u32; 8],
        stats: &mut PmpRtkitStats,
        t0: u64,
    ) -> Result<Option<bool>, String> {
        let msg = {
            let Some(mbox) = self.mbox.as_ref() else {
                return Ok(None);
            };
            match mbox.recv() {
                Some(m) => m,
                None => return Ok(None),
            }
        };
        let (ep, data) = (msg.ep, msg.data);
        match ep {
            EP_MGMT => {
                stats.mgmt += 1;
                match mgmt_type(data) {
                    MGMT_HELLO => {
                        let (min, max) = (data as u16, (data >> 16) as u16);
                        let version = max.min(VERSION_MAX);
                        if version < min.max(VERSION_MIN) {
                            return Err(format!("PMP RTKit version mismatch: {min}..{max}"));
                        }
                        self.rtkit_ver = version;
                        self.post_raw(EP_MGMT, hello_reply(version))?;
                    }
                    MGMT_EPMAP => {
                        let base = ((data >> EPMAP_BASE_SHIFT) & EPMAP_BASE_MASK) as usize;
                        let last = (data & EPMAP_LAST) != 0;
                        self.endpoints[base] |= data as u32;
                        self.post_raw(EP_MGMT, epmap_reply(base as u8, last))?;
                        if last {
                            for sys_ep in PMP_SYSTEM_ENDPOINTS {
                                if self.has_endpoint(sys_ep) {
                                    self.post_raw(EP_MGMT, startep(sys_ep))?;
                                }
                            }
                        }
                    }
                    MGMT_IOP_PWR_STATE_ACK => {
                        self.iop_power = data as u16;
                        if (self.iop_power & PWR_STATE_MASK) == PWR_ON && !self.ap_pwr_sent {
                            self.ap_pwr_sent = true;
                            self.post_raw(EP_MGMT, pwr_state(MGMT_AP_PWR_STATE, PWR_ON))?;
                        }
                    }
                    MGMT_AP_PWR_STATE => {
                        self.ap_power = data as u16;
                        if (self.ap_power & PWR_STATE_MASK) == PWR_ON && !self.ep20_started {
                            if !self.has_endpoint(PMP_EP_APP) {
                                return Err(format!("PMP RTKit did not advertise ep={PMP_EP_APP:#x}"));
                            }
                            self.ep20_started = true;
                            self.post_raw(EP_MGMT, startep(PMP_EP_APP))?;
                            let dt_us = timer::monotonic_ns().saturating_sub(t0) / 1000;
                            plog!(
                                "[pmp] RTKit v{} Running in {dt_us}us (iop_pwr={:#x} ap_pwr={:#x} ep4_echo={} ep7_echo={}) -> STARTEP(0x20)",
                                self.rtkit_ver,
                                self.iop_power,
                                self.ap_power,
                                stats.ep4_echo,
                                stats.ep7_echo,
                            );
                        }
                    }
                    _ => {
                        stats.unhandled += 1;
                        if stats.unhandled_log.len() < 16 {
                            stats.unhandled_log.push((ep, data));
                            plog!("[pmp] unhandled ep={ep:#x} data={data:#x}");
                        }
                    }
                }
            }
            EP_CRASHLOG => {
                if mgmt_type(data) == BUFFER_REQUEST {
                    if self.crashlog_iova != 0 {
                        let ascii = self.dump_crashlog_ascii(self.crashlog_iova);
                        return Err(format!(
                            "PMP firmware crashed! iova={:#x} dart_fault={:?} log={ascii:?}",
                            self.crashlog_iova,
                            self.take_dart_fault()
                        ));
                    }
                    let pages = ((data >> BUFFER_SIZE_SHIFT) & BUFFER_SIZE_MASK) as u8;
                    let orig = data & BUFFER_IOVA_MASK;
                    let iova = if orig == 0 && pages != 0 {
                        self.alloc_rtkit_buf(EP_CRASHLOG, pages as usize * BUFFER_PAGE)?
                    } else {
                        orig
                    };
                    self.crashlog_iova = iova;
                    stats.bufs += 1;
                    self.post_raw(EP_CRASHLOG, buffer_msg(BUFFER_REQUEST, pages, iova))?;
                }
            }
            EP_SYSLOG => {
                match mgmt_type(data) {
                    BUFFER_REQUEST => {
                        let pages = ((data >> BUFFER_SIZE_SHIFT) & BUFFER_SIZE_MASK) as u8;
                        let orig = data & BUFFER_IOVA_MASK;
                        if orig == 0 && pages != 0 {
                            let iova = self.alloc_rtkit_buf(EP_SYSLOG, pages as usize * BUFFER_PAGE)?;
                            stats.bufs += 1;
                            self.post_raw(EP_SYSLOG, buffer_msg(BUFFER_REQUEST, pages, iova))?;
                        }
                    }
                    SYSLOG_INIT => {
                        stats.sys += 1;
                    }
                    SYSLOG_LOG => {
                        stats.sys += 1;
                        self.post_raw(EP_SYSLOG, data)?;
                    }
                    _ => {
                        stats.unhandled += 1;
                        if stats.unhandled_log.len() < 16 {
                            stats.unhandled_log.push((ep, data));
                        }
                    }
                }
            }
            EP_IOREPORT => {
                match mgmt_type(data) {
                    BUFFER_REQUEST => {
                        let pages = ((data >> BUFFER_SIZE_SHIFT) & BUFFER_SIZE_MASK) as u8;
                        let orig = data & BUFFER_IOVA_MASK;
                        if orig == 0 && pages != 0 {
                            let iova = self.alloc_rtkit_buf(EP_IOREPORT, pages as usize * BUFFER_PAGE)?;
                            stats.bufs += 1;
                            self.post_raw(EP_IOREPORT, buffer_msg(BUFFER_REQUEST, pages, iova))?;
                        }
                    }
                    IOREPORT_UNKNOWN1 | IOREPORT_UNKNOWN2 => {
                        // `§9.17.3`: PMP `EP 4` MUST echo BOTH `0x8` and `0xc` verbatim!
                        stats.ep4_echo += 1;
                        self.post_raw(EP_IOREPORT, data)?;
                    }
                    _ => {
                        stats.unhandled += 1;
                        if stats.unhandled_log.len() < 16 {
                            stats.unhandled_log.push((ep, data));
                            plog!("[pmp] unhandled ep={ep:#x} data={data:#x}");
                        }
                    }
                }
            }
            EP_SYSTEM7 => {
                match mgmt_type(data) {
                    BUFFER_REQUEST => {
                        // `§9.17.3`: PMP `EP 7` buffer requests MUST reply with `type = 5` (NOT `1`)!
                        let pages = ((data >> BUFFER_SIZE_SHIFT) & BUFFER_SIZE_MASK) as u8;
                        let orig = data & BUFFER_IOVA_MASK;
                        let iova = if orig == 0 && pages != 0 {
                            self.alloc_rtkit_buf(EP_SYSTEM7, pages as usize * BUFFER_PAGE)?
                        } else {
                            orig
                        };
                        stats.bufs += 1;
                        self.post_raw(EP_SYSTEM7, buffer_msg(SYSTEM7_BUF_REPLY_TYPE, pages, iova))?;
                    }
                    IOREPORT_UNKNOWN1 | IOREPORT_UNKNOWN2 => {
                        stats.ep7_echo += 1;
                        self.post_raw(EP_SYSTEM7, data)?;
                    }
                    _ => {
                        stats.unhandled += 1;
                        if stats.unhandled_log.len() < 16 {
                            stats.unhandled_log.push((ep, data));
                            plog!("[pmp] unhandled ep={ep:#x} data={data:#x}");
                        }
                    }
                }
            }
            EP_OSLOG => {
                if (data >> OSLOG_TYPE_SHIFT) == OSLOG_INIT {
                    let bytes = ((data >> OSLOG_SIZE_SHIFT) & OSLOG_SIZE_MASK) as usize;
                    let orig = data & OSLOG_IOVA_MASK;
                    if orig == 0 && bytes != 0 {
                        let iova = self.alloc_rtkit_buf(EP_OSLOG, bytes)?;
                        stats.bufs += 1;
                        self.post_raw(EP_OSLOG, oslog_msg(OSLOG_ACK, bytes as u64, iova))?;
                    }
                }
            }
            PMP_EP_APP => {
                stats.app += 1;
                crate::drv::mailbox::pmp_request(timer::monotonic_ns());
                let replied = self.handle_ep20_msg(data, adt, ep20_counts);
                if replied.is_ok() {
                    crate::drv::mailbox::pmp_replied(timer::monotonic_ns());
                }
                return replied.map(Some);
            }
            _ => {
                stats.unhandled += 1;
                if stats.unhandled_log.len() < 16 {
                    stats.unhandled_log.push((ep, data));
                    plog!("[pmp] unhandled ep={ep:#x} data={data:#x}");
                }
            }
        }
        Ok(Some(false))
    }

    fn boot_and_bootstrap_ep20(
        &mut self,
        adt: &AdtView<'_>,
        asc_ctrl: &Regs,
        t0: u64,
    ) -> Result<(), String> {
        let mut ep20_counts = [0u32; 8];
        let mut stats = PmpRtkitStats::default();
        let mut advertised = false;
        let deadline = t0 + 3_000_000_000;

        loop {
            match self.pump_mbox_once(Some(adt), &mut ep20_counts, &mut stats, t0)? {
                Some(true) => {
                    advertised = true;
                }
                Some(false) => {}
                None => {
                    let st = self.ptd_read.r64(PMP_PTD_STATUS_READ_OFF);
                    if advertised && (st & PMP_STATUS_READY) != 0 {
                        break;
                    }
                    if timer::monotonic_ns() >= deadline {
                        let fault = self.take_dart_fault();
                        let ps_ack = self.ptd_read.r64(PMP_PTD_PS_ACK_READ_OFF);
                        let cpu_ctrl = asc_ctrl.r32(ASC_CPU_CONTROL);
                        let crash = self.dump_crashlog_ascii(self.crashlog_iova);
                        return Err(format!(
                            "PMP boot timeout: ver={} iop_pwr={:#x} ap_pwr={:#x} ep20_started={} mgmt={} bufs={} ep4={} ep7={} sys={} app={} unk={} unk_log={:x?} ep20={ep20_counts:?} adv={advertised} status={st:#x} ps_ack={ps_ack:#x} cpu_ctrl={cpu_ctrl:#x} dart_fault={fault:?} crash={crash:?}",
                            self.rtkit_ver,
                            self.iop_power,
                            self.ap_power,
                            self.ep20_started,
                            stats.mgmt,
                            stats.bufs,
                            stats.ep4_echo,
                            stats.ep7_echo,
                            stats.sys,
                            stats.app,
                            stats.unhandled,
                            stats.unhandled_log,
                        ));
                    }
                    timer::delay_us(50);
                }
            }
        }
        plog!(
            "[pmp] ep=0x20 bootstrap OK (mgmt={} bufs={} ep4={} ep7={} sys={} app={} unk={}): iova={} malloc={} free={} setbuf={} reg_ioreg={} set_ioreg={} done={} unk_ep20={}",
            stats.mgmt, stats.bufs, stats.ep4_echo, stats.ep7_echo, stats.sys, stats.app, stats.unhandled,
            ep20_counts[0], ep20_counts[1], ep20_counts[2], ep20_counts[3],
            ep20_counts[4], ep20_counts[5], ep20_counts[6], ep20_counts[7]
        );
        Ok(())
    }

    /// Every request gets its reply. Without the boot ADT (after bootstrap) a nub property reads as absent.
    fn handle_ep20_msg(&mut self, msg: u64, adt: Option<&AdtView<'_>>, counts: &mut [u32; 8]) -> Result<bool, String> {
        let req = PmpAppReq::decode(msg);
        let reply = match req {
            PmpAppReq::GetIovaTable => {
                counts[0] += 1;
                // `t8132` has no `pio-ranges`; reply plain `0x11 << 48` (`§9.17.3`).
                pmp_app_reply(0x10, 0)
            }
            PmpAppReq::Malloc { bytes } => {
                counts[1] += 1;
                let pool = self.pool.as_ref().ok_or("missing PMP DART pool")?;
                let iova = pool
                    .borrow_mut()
                    .alloc_and_map(bytes, false)
                    .map_err(|e| format!("PMP MALLOC({bytes:#x}): {e:?}"))?;
                pmp_app_reply(0x12, iova)
            }
            PmpAppReq::Free { iova } => {
                counts[2] += 1;
                if let Some(pool) = self.pool.as_ref() {
                    pool.borrow_mut().free_iova(iova)
                        .map_err(|e| format!("PMP FREE({iova:#x}) retained DMA: {e:?}"))?;
                }
                pmp_app_reply(0x14, 0)
            }
            PmpAppReq::SetBuf { desc_iova } => {
                counts[3] += 1;
                let pool = self.pool.as_ref().ok_or("missing PMP DART pool")?;
                let mut raw = [0u8; 8];
                if !pool.borrow().read_iova(desc_iova, &mut raw) {
                    return Err(format!("PMP SET_BUF unreadable iova={desc_iova:#x}"));
                }
                self.value_buf_iova = u64::from_le_bytes(raw);
                pmp_app_reply(0x30, 0)
            }
            PmpAppReq::RegisterIoreg { desc_iova } => {
                counts[4] += 1;
                let pool = self.pool.as_ref().ok_or("missing PMP DART pool")?;
                let mut desc_bytes = [0u8; 0x50];
                if !pool.borrow().read_iova(desc_iova, &mut desc_bytes) {
                    return Err(format!("PMP REGISTER_IOREG unreadable iova={desc_iova:#x}"));
                }
                let name_end = desc_bytes[..0x30].iter().position(|&b| b == 0).unwrap_or(0x30);
                let name = core::str::from_utf8(&desc_bytes[..name_end]).unwrap_or("");
                let mut size = u32::from_le_bytes([
                    desc_bytes[0x40],
                    desc_bytes[0x41],
                    desc_bytes[0x42],
                    desc_bytes[0x43],
                ]);
                let wire_index = u32::from_le_bytes([
                    desc_bytes[0x48],
                    desc_bytes[0x49],
                    desc_bytes[0x4a],
                    desc_bytes[0x4b],
                ]) as u16;
                if let Some(val) = pmp_t8132_monitor_override(name, size) {
                    let _ = pool.borrow().write_iova(self.value_buf_iova, &val.to_le_bytes());
                } else if size == 0 {
                    if let Some(prop) = adt.and_then(|adt| adt.pmp_nub_prop(name)) {
                        if self.value_buf_iova != 0 && !prop.is_empty() {
                            let _ = pool.borrow().write_iova(self.value_buf_iova, prop);
                        }
                        size = prop.len() as u32;
                    }
                }
                self.ioreg_sizes.insert(wire_index, size);
                pmp_app_reply(0x32, u64::from(size))
            }
            PmpAppReq::SetIoreg { wire_index } => {
                counts[5] += 1;
                let sz = self.ioreg_sizes.get(&wire_index).copied().unwrap_or(0);
                pmp_app_reply(0x34, u64::from(sz))
            }
            PmpAppReq::AdvertiseDone => {
                counts[6] += 1;
                let rep = pmp_app_reply(0x36, PMP_ADVERTISE_DONE_VAL_T8132);
                self.post_raw(PMP_EP_APP, rep)?;
                return Ok(true);
            }
            PmpAppReq::Unknown { opc, .. } => {
                counts[7] += 1;
                plog!("[pmp] ep=0x20 unknown opc={opc:#x} msg={msg:#x}");
                pmp_app_reply(opc, 0)
            }
        };
        self.post_raw(PMP_EP_APP, reply)?;
        Ok(false)
    }

    fn pump_ep20_once(&mut self, adt: Option<&AdtView<'_>>, counts: &mut [u32; 8]) -> Result<Option<bool>, String> {
        let mut stats = PmpRtkitStats::default();
        self.pump_mbox_once(adt, counts, &mut stats, 0)
    }

    /// Answers what PMP posted since the last call (syslog and ioreport acks, buffer and
    /// `EP 0x20` requests), so its outbox never sits full. An empty outbox costs one status
    /// read; a longer queue waits for the next call. A failed link is logged and left alone.
    pub fn service_mbox(&mut self) {
        let mut stats = core::mem::take(&mut self.stats);
        let mut counts = [0u32; 8];
        let mut handled = 0;
        for _ in 0..MBOX_SERVICE_BATCH {
            match self.pump_mbox_once(None, &mut counts, &mut stats, 0) {
                Ok(Some(_)) => handled += 1,
                Ok(None) => break,
                Err(e) => {
                    plog!("[pmp] RTKit link stopped: {e} dart_fault={:?}", self.take_dart_fault());
                    self.mbox = None;
                    crate::drv::mailbox::pmp_detached();
                    break;
                }
            }
        }
        if self.mbox.is_some() {
            crate::drv::mailbox::pmp_serviced(handled, timer::monotonic_ns());
        }
        self.stats = stats;
    }

    fn run_t8132_event_config_finalization(&mut self, adt: &AdtView<'_>) -> Result<(), String> {
        let evt = Regs::map(PMP_EVENT_CFG_BASE_T8132, 0x4000)
            .map_err(|e| format!("map PMP event cfg: {e}"))?;
        let ltr = Regs::map(PMC_LTR_VAL_PA_T8132, 0x4000)
            .map_err(|e| format!("map PMC LTR: {e}"))?;
        let mut dummy = [0u32; 8];

        // Step 5a (`§9.17.3`): enable ALL 4 `PMC_DVFM_IF` static voters (`PMP|CLPC|GFX|AP = 0xf`)
        // on `DCS` (`+0x00`), `SOC` (`+0x04`), and `DISP` (`+0x08`).
        let mut before_en = [0u32; 3];
        for (i, off) in [0x00u32, 0x04, 0x08].into_iter().enumerate() {
            let old = evt.r32(off);
            before_en[i] = old;
            evt.w32(off, old | 0xf);
        }

        // Step 5b (`§9.17.3`): enable `PMC` LTR interface (`+0x24 |= 3`, `0x3_8286_0000 = 0xffff_ffff`).
        evt.w32(0x24, (evt.r32(0x24) & !3) | 3);
        ltr.w32(0x00, 0xffff_ffff);

        // Step 5c (`§9.17.3`): confirm `AGX` (`BIT(12)`) ACK cleanly.
        evt.w32(0x20, evt.r32(0x20) | (1 << 2));
        self.ps_req_shadow |= 1u64 << PMP_PS_BIT_AGX;
        self.ptd_write.w64(PMP_PTD_PS_REQ_WRITE_OFF, self.ps_req_shadow);
        let t1 = timer::monotonic_ns();
        while (self.ptd_read.r64(PMP_PTD_PS_ACK_READ_OFF) & (1u64 << PMP_PS_BIT_AGX)) == 0 {
            let _ = self.pump_ep20_once(Some(adt), &mut dummy)?;
            if timer::monotonic_ns().saturating_sub(t1) >= ACK_TIMEOUT_NS {
                plog!(
                    "[pmp] event-cfg warn: AGX BIT(12) ack timeout (ack={:#x}); continuing",
                    self.ptd_read.r64(PMP_PTD_PS_ACK_READ_OFF)
                );
                break;
            }
            timer::delay_us(50);
        }
        evt.w32(0x20, evt.r32(0x20) & !(1 << 2));
        plog!(
            "[pmp] PMC voters enabled ({before_en:x?} -> [{:#x},{:#x},{:#x}]) ps_req={:#x} ps_ack={:#x}",
            evt.r32(0x00),
            evt.r32(0x04),
            evt.r32(0x08),
            self.ps_req_shadow,
            self.ptd_read.r64(PMP_PTD_PS_ACK_READ_OFF),
        );
        Ok(())
    }

    pub fn read_dvfs_state(&self) -> PmpDvfsSnapshot {
        PmpDvfsSnapshot {
            pmp_status: self.ptd_read.r64(PMP_PTD_STATUS_READ_OFF),
            dcs_state: self.ptd_read.r64(PMP_PTD_DVFS_DCS_READ_OFF),
            soc_state: self.ptd_read.r64(PMP_PTD_DVFS_SOC_READ_OFF),
            disp_state: self.ptd_read.r64(PMP_PTD_DVFS_DISP_READ_OFF),
            pmc_dcs: self.pmc_rail_state.r32(0x00),
            pmc_soc: self.pmc_rail_state.r32(0x04),
            pmc_disp: self.pmc_rail_state.r32(0x08),
            ave_vote_rb: self.ptd_read.r64(pmp_dvfs_read_off(PMP_DVFS_SLOT_AVE)),
            msr_vote_rb: self.ptd_read.r64(pmp_dvfs_read_off(PMP_DVFS_SLOT_MSR)),
            dcs_stamp: self.ptd_read.r64(PMP_PTD_DVFS_DCS_READ_OFF + 8),
            soc_stamp: self.ptd_read.r64(PMP_PTD_DVFS_SOC_READ_OFF + 8),
            ap_vote_rb: self.pmc_ap_voter.r32(0x00),
            ap_pending: self.ap_vote_pending(),
        }
    }

    /// The PMC has yet to acknowledge the `AP` voter's last word.
    fn ap_vote_pending(&self) -> bool {
        self.pmc_ap_voter.r32(0x04) & (1 << 3) != 0
    }

    /// One line on the votes in force and what both rail banks prove about the rails.
    fn log_votes(&mut self, what: &str) {
        let s = self.read_dvfs_state();
        // Only an acknowledged AP vote is a floor the rails must respect.
        let (dcs, soc) = if self.ap_pmc_voted && !s.ap_pending { (PMP_DCS_MAX, PMP_PERF_VOVD) } else { (0, 0) };
        let (ptd, pmc) = (&mut self.ptd_rails, &mut self.pmc_rails);
        plog!(
            "[pmp] {what}: votes AVE={:#x} MSR={:#x} AP={:#x}{} ps_req={:#x} status={:#x} PTD(DCS {} @{:#x} SOC {} @{:#x} DISP {}) PMC(DCS {} SOC {} DISP {}) dart_fault={:?}",
            s.ave_vote_rb,
            s.msr_vote_rb,
            s.ap_vote_rb,
            if s.ap_pending { " unacknowledged" } else { "" },
            self.ps_req_shadow,
            s.pmp_status,
            ptd.decode(RailId::Dcs, s.dcs_state, dcs),
            s.dcs_stamp,
            ptd.decode(RailId::Soc, s.soc_state, soc),
            s.soc_stamp,
            ptd.decode(RailId::Disp, s.disp_state, 0),
            pmc.decode(RailId::Dcs, u64::from(s.pmc_dcs), dcs),
            pmc.decode(RailId::Soc, u64::from(s.pmc_soc), soc),
            pmc.decode(RailId::Disp, u64::from(s.pmc_disp), 0),
            self.take_dart_fault(),
        );
    }

    pub fn take_dart_fault(&self) -> Option<apple_dart::DartFault> {
        self.pool.as_ref().and_then(|p| p.borrow().take_fault())
    }

    /// Votes `VENC-AVE-VMAX` (`0x3_803d_0d08`, `SOC=2` `760 mV`) + `MSR-SOC-VMAX` (`0x3_803d_0d18`)
    /// with `DCS_F6 = 5` (`0x2005_0000_0000_0002`, `§9.17.4`) after asserting `SOC-DEV-PS-REQ`
    /// `AVE(19) | MSR(21)` (`0x0028_0000`). Returns once PMP reads both votes back, or after 30 ms.
    pub fn boost_video_vmax(&mut self) {
        // The PMC sees a withdrawn AP vote through before the next one is cast.
        while !self.poll_ap_release(timer::monotonic_ns()) {
            self.service_mbox();
            timer::delay_us(100);
        }
        self.ps_req_shadow |= (1u64 << PMP_PS_BIT_AVE) | (1u64 << PMP_PS_BIT_MSR);
        self.ptd_write.w64(PMP_PTD_PS_REQ_WRITE_OFF, self.ps_req_shadow);
        self.ptd_write.w64(pmp_dvfs_write_off(PMP_DVFS_SLOT_AVE), PMP_VOTE_VMAX_DCS5);
        self.ptd_write.w64(pmp_dvfs_write_off(PMP_DVFS_SLOT_MSR), PMP_VOTE_VMAX_DCS5);
        self.video_boosted = true;

        // The rail words do not follow the votes on every machine, so they end no wait.
        let start = timer::monotonic_ns();
        while timer::monotonic_ns().saturating_sub(start) < 30_000_000 {
            self.service_mbox();
            let now = self.read_dvfs_state();
            if now.ave_vote_rb == PMP_VOTE_VMAX_DCS5 && now.msr_vote_rb == PMP_VOTE_VMAX_DCS5 {
                break;
            }
            timer::delay_us(200);
        }
        self.log_votes("VMAX vote");
    }

    /// Votes `SOC_VOVD` (`3`, `790 mV`) + `DCS_F6` (`5`, `870 mV`) via direct `PMC_DVFM_IF` `AP`
    /// voter (`0x3_8280_c000`, Agent 3) and waits for hardware ACK (`0x3_8280_c004 BIT(3) == 0`,
    /// `§9.17.4`). Safe because `PMC` arbitrates SPMI voltage + clock transitions atomically.
    pub fn boost_video_vovd(&mut self) {
        let old = self.pmc_ap_voter.r32(0x00);
        let vote = (old & !0x00ff) | pmc_ap_vote_word(PMP_DCS_MAX, PMP_PERF_VOVD, 0);
        self.pmc_ap_voter.w32(0x00, vote);
        self.ap_pmc_voted = true;
        self.ap_release_ns = None;
        let start = timer::monotonic_ns();
        while timer::monotonic_ns().saturating_sub(start) < AP_ACK_TIMEOUT_NS {
            self.service_mbox();
            if !self.ap_vote_pending() {
                break;
            }
            timer::delay_us(100);
        }
        self.log_votes("VOVD vote");
    }

    /// True while every video vote (`VMAX` DVFS slots and the `AP` PMC voter) is raised.
    pub fn video_voted(&self) -> bool {
        self.video_boosted && self.ap_pmc_voted
    }

    /// True while any video vote is raised or its withdrawal is unacknowledged.
    pub fn holds_video_votes(&self) -> bool {
        self.video_boosted || self.ap_pmc_voted || self.ap_release_ns.is_some()
    }

    /// Whether no withdrawn `AP` vote awaits its acknowledgement at `now_ns`.
    fn poll_ap_release(&mut self, now_ns: u64) -> bool {
        let Some(since) = self.ap_release_ns else { return true };
        let pending = self.ap_vote_pending();
        if pending && now_ns.saturating_sub(since) < AP_ACK_TIMEOUT_NS {
            return false;
        }
        if pending {
            plog!("[pmp] the PMC did not acknowledge the withdrawn AP vote");
        }
        self.ap_release_ns = None;
        true
    }

    /// One step of a release, without waiting: withdraws the `AP` PMC vote, and once that is
    /// acknowledged drops the `AVE` and `MSR` DVFS votes back to idle (`0x2000_0000_0000_0000`,
    /// `§9.17.4`). True when no vote is left. `SOC-DEV-PS-REQ` stays as it is: the engines may
    /// still be powered.
    pub fn release_step(&mut self, now_ns: u64) -> bool {
        if self.ap_pmc_voted {
            let old = self.pmc_ap_voter.r32(0x00);
            self.pmc_ap_voter.w32(0x00, old & !0x00ff);
            self.ap_pmc_voted = false;
            self.ap_release_ns = Some(now_ns);
        }
        if !self.poll_ap_release(now_ns) {
            return false;
        }
        if self.video_boosted {
            self.ptd_write.w64(pmp_dvfs_write_off(PMP_DVFS_SLOT_AVE), PMP_VOTE_DROP);
            self.ptd_write.w64(pmp_dvfs_write_off(PMP_DVFS_SLOT_MSR), PMP_VOTE_DROP);
            self.video_boosted = false;
            self.release_unlogged = true;
        }
        true
    }

    /// Releases every video vote, waiting for the PMC's acknowledgement (at most 200 ms).
    pub fn release_video_votes(&mut self) {
        while !self.release_step(timer::monotonic_ns()) {
            self.service_mbox();
            timer::delay_us(100);
        }
    }

    /// Logs the readbacks of a release once, for a caller that gave PMP time to take it up.
    pub fn log_released(&mut self) {
        if core::mem::take(&mut self.release_unlogged) && !self.holds_video_votes() {
            self.log_votes("video votes released");
        }
    }

    /// Releases the video votes and, after a `VMAX` vote, clears their `SOC-DEV-PS-REQ` bits
    /// (`19`, `21`) once the engines are powered down (`§9.17.4`).
    pub fn drop_video_vmax(&mut self) {
        let boosted = self.video_boosted;
        self.release_video_votes();
        if !boosted {
            return;
        }
        self.ps_req_shadow &= !((1u64 << PMP_PS_BIT_AVE) | (1u64 << PMP_PS_BIT_MSR));
        self.ptd_write.w64(PMP_PTD_PS_REQ_WRITE_OFF, self.ps_req_shadow);
        timer::delay_us(5_000);
        self.log_votes("VMAX dropped");
    }
}

impl Drop for ApplePmp {
    /// Drops video votes and pins all live `dart-pmp` DMA buffers (`PMP` is `no-shutdown` on
    /// `t8132`, so `DMA_OWNER_PMP` stays set for safe reboot).
    fn drop(&mut self) {
        self.drop_video_vmax();
        let fault = self.take_dart_fault();
        if let Some(pool) = self.pool.take() {
            pool.borrow_mut().pin_all_forever();
        }
        self.mbox.take();
        plog!("[pmp] video votes dropped; PMP DMA pinned (no-shutdown, dart_fault={fault:?})");
    }
}
