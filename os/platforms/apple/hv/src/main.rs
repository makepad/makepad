//! MakepadOS Apple Silicon EL2 Hypervisor Tracer (`apple_hv.Image`).
//!
//! Entered at `EL=2`, `MMU=off`, `x0 = fdt_pa` directly from unmodified Stage-1 `v15` hotload.
//! Brings up EL2 Stage-1 identity MMU, `MAKEPAD1` USB-C RPC + self-hotload, Stage-2 guest MMU
//! shielding `apple_hv` RAM + debug USB-C port, and the interactive guest/watchpoint loop.
#![no_std]
#![no_main]

mod adt_live;
mod entry;
mod mmu_el2;
mod smp;
mod sptm;
mod sptm_io;
mod usb_el2;
mod watch;

use core::arch::asm;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};
use entry::{GuestFrame, EXIT_FAULT_PAUSED, EXIT_HVC_STOP, EXIT_YIELD_POLL};
use makepad_os_core::{
    arm64::ImageHeader,
    dtb::{DtbMemRegion, DtbView},
};
use makepad_os_apple_core::hv_wire::{
    encode_reply_frame, watch_flags, DartTranslateReply, GuestAction, GuestKind, GuestState,
    HvMode, HvOp, HvRequest, HvStatus, JitExecReply, PingInfoReply, WatchSpec,
};
use makepad_os_apple_core::{
    apple_silicon::ApplePlatformInfo,
    xnu_patch::{XNU_BUNDLE_HDR_LEN, XNU_BUNDLE_MAGIC},
};
use mmu_el2::El2S1Pool;
use sptm::SPTM;
use usb_el2::{HvUsb, MmioWin, UsbHwConfig};
use watch::{SyncCell, TRAP_CTX, TRACE_RING};

static S1_POOL: SyncCell<El2S1Pool> = SyncCell::new(El2S1Pool::new());
static MEM_READ_SCRATCH: SyncCell<[u8; 32768]> = SyncCell::new([0u8; 32768]);
static TRACE_PULL_SCRATCH: SyncCell<[u8; 8 + 32768]> = SyncCell::new([0u8; 8 + 32768]);
static WDT_REG0_PA: AtomicU64 = AtomicU64::new(0);

struct HvState {
    chip_id: u32,
    boot_cpu: usize,
    fdt_pa: u64,
    guest_arena: DtbMemRegion,
    guest_managed_start: u64,
    guest_managed_end: u64,
    guest_state: GuestState,
    guest_entry: u64,
    guest_loaded_len: u64,
    guest_frame: GuestFrame,
    wdt_reg0: Option<MmioWin>,
}

fn wdt_arm_recovery(wdt: Option<MmioWin>, secs: u32) {
    let Some(w) = wdt else { return };
    let bite = secs.clamp(1, 170).saturating_mul(24_000_000);
    for (off, val) in [(0x1c, 0), (0x10, 0), (0x14, bite), (0x18, bite), (0x1c, 4), (0x10, 0)] {
        let _ = w.write(off, val);
    }
}

fn wdt_disarm_recovery(wdt: Option<MmioWin>) {
    let Some(w) = wdt else { return };
    for off in [0x0c, 0x1c, 0x2c] {
        let _ = w.write(off, 0);
    }
}

impl HvState {
    fn reset_guest_el1(&mut self) {
        self.guest_frame = GuestFrame::ZERO;
        self.guest_frame.elr_el2 = self.guest_entry;
        // EL1h (M[3:0] = 0b0101), DAIF masked (0x3c5), matching ARM64 Linux/bare-metal Image boot.
        self.guest_frame.spsr_el2 = 0x3c5;
        self.guest_frame.x[0] = self.fdt_pa;

        // Reset guest EL1 system registers via VHE `*_EL12` encodings (S3_5_*, E2H=1).
        // SAFETY: E2H=1 is active; *_EL12 registers target the EL1 guest without disturbing EL2.
        unsafe {
            let sctlr_off: u64 = 0x30d0_0800; // MMU off, caches off, RES1 bits set
            asm!(
                "msr S3_5_C1_C0_0, {sctlr}",   // SCTLR_EL12
                "msr S3_5_C2_C0_2, xzr",       // TCR_EL12
                "msr S3_5_C2_C0_0, xzr",       // TTBR0_EL12
                "msr S3_5_C2_C0_1, xzr",       // TTBR1_EL12
                "msr S3_5_C12_C0_0, xzr",      // VBAR_EL12
                "msr S3_5_C1_C0_2, {cpacr}",   // CPACR_EL12
                "msr cntvoff_el2, xzr",
                "msr cnthctl_el2, {cnthctl}",
                "msr sp_el1, xzr",
                "isb",
                sctlr = in(reg) sctlr_off,
                cpacr = in(reg) (3u64 << 20),
                cnthctl = in(reg) 0xc03u64, // E2H=1: allow EL1/EL0 physical + virtual counter access
                options(nostack),
            );
        }
    }

    fn dispatch_rpc(&mut self, req_bytes: &[u8], out: &mut [u8]) -> usize {
        let req = match HvRequest::decode(req_bytes) {
            Ok(r) => r,
            Err(_) => {
                return encode_reply_frame(HvOp::PingInfo, HvStatus::InvalidRequest, &[], out).unwrap_or(0);
            }
        };
        let op = req.op();
        // SAFETY: single boot-CPU EL2 owner.
        let ctx = unsafe { &mut *TRAP_CTX.get() };

        match req {
            HvRequest::PingInfo => {
                let watch_count = {
                    let _g = smp::WATCH_LOCK.lock();
                    ctx.watches.count()
                };
                let info = PingInfoReply {
                    mode: HvMode::HvEl2,
                    guest_state: self.guest_state,
                    el: 2,
                    chip_id: self.chip_id,
                    watch_count,
                    ring_used: TRACE_RING.used_bytes() as u32,
                    ring_drops: TRACE_RING.drops(),
                    guest_pc: self.guest_frame.elr_el2,
                    guest_esr: ctx.last_esr,
                    guest_far: ctx.last_far,
                    guest_hpfar: ctx.last_hpfar,
                };
                let mut body = [0u8; PingInfoReply::WIRE_LEN];
                let n = info.encode(&mut body).unwrap_or(0);
                encode_reply_frame(op, HvStatus::Ok, &body[..n], out).unwrap_or(0)
            }
            HvRequest::RegRead { pa, width } => match entry::guarded_read(pa, width) {
                Some(v) => encode_reply_frame(op, HvStatus::Ok, &v.to_le_bytes(), out).unwrap_or(0),
                None => encode_reply_frame(op, HvStatus::Fault, &[], out).unwrap_or(0),
            },
            HvRequest::RegWrite { pa, width, val } => {
                let st = if entry::guarded_write(pa, width, val) { HvStatus::Ok } else { HvStatus::Fault };
                encode_reply_frame(op, st, &[], out).unwrap_or(0)
            }
            HvRequest::MemRead { pa, len } => {
                let n = (len as usize).min(out.len().saturating_sub(32));
                // SAFETY: boot-CPU RPC handler is the sole accessor of `MEM_READ_SCRATCH`.
                let tmp = unsafe { &mut *MEM_READ_SCRATCH.get() };
                if n > tmp.len() {
                    return encode_reply_frame(op, HvStatus::BufferTooSmall, &[], out).unwrap_or(0);
                }
                for (i, dst) in tmp[..n].iter_mut().enumerate() {
                    let Some(b) = entry::guarded_read(pa.wrapping_add(i as u64), 1) else {
                        return encode_reply_frame(op, HvStatus::Fault, &[], out).unwrap_or(0);
                    };
                    *dst = b as u8;
                }
                encode_reply_frame(op, HvStatus::Ok, &tmp[..n], out).unwrap_or(0)
            }
            HvRequest::MemWrite { pa, data } => {
                for (i, &b) in data.iter().enumerate() {
                    if !entry::guarded_write(pa.wrapping_add(i as u64), 1, u64::from(b)) {
                        return encode_reply_frame(op, HvStatus::Fault, &[], out).unwrap_or(0);
                    }
                }
                entry::clean_dcache(pa, data.len());
                encode_reply_frame(op, HvStatus::Ok, &[], out).unwrap_or(0)
            }
            HvRequest::WatchAdd(spec) => {
                let ok = {
                    let _g = smp::WATCH_LOCK.lock();
                    ctx.s2.is_some_and(|s2| ctx.watches.add(&s2, &mut ctx.pool, spec))
                };
                let st = if ok { HvStatus::Ok } else { HvStatus::OutOfMemory };
                encode_reply_frame(op, st, &[], out).unwrap_or(0)
            }
            HvRequest::WatchDel { id } => {
                let ok = {
                    let _g = smp::WATCH_LOCK.lock();
                    ctx.s2.is_some_and(|s2| ctx.watches.remove(&s2, &mut ctx.pool, id))
                };
                let st = if ok { HvStatus::Ok } else { HvStatus::InvalidRequest };
                encode_reply_frame(op, st, &[], out).unwrap_or(0)
            }
            HvRequest::WatchClear => {
                {
                    let _g = smp::WATCH_LOCK.lock();
                    if let Some(s2) = ctx.s2 {
                        // Always preserve system shields (`id >= 0xff00`)!
                        ctx.watches.clear(&s2, &mut ctx.pool, true);
                    }
                }
                encode_reply_frame(op, HvStatus::Ok, &[], out).unwrap_or(0)
            }
            HvRequest::WatchList => {
                let mut body = [0u8; WatchSpec::WIRE_LEN * makepad_os_apple_core::hv_wire::HV_MAX_WATCHPOINTS];
                let mut pos = 0usize;
                {
                    let _g = smp::WATCH_LOCK.lock();
                    for w in ctx.watches.iter() {
                        if let Ok(n) = w.encode(&mut body[pos..]) {
                            pos += n;
                        }
                    }
                }
                encode_reply_frame(op, HvStatus::Ok, &body[..pos], out).unwrap_or(0)
            }
            HvRequest::DartTranslate { dart_pa, sid, iova } => {
                match sptm::translate_dart_iova(&ctx.live, dart_pa, sid, iova) {
                    Some((pa, pte, matched_dart_pa, matched_sid)) => {
                        let rep = DartTranslateReply { pa, pte, dart_pa: matched_dart_pa, sid: matched_sid };
                        let mut body = [0u8; DartTranslateReply::WIRE_LEN];
                        let n = rep.encode(&mut body).unwrap_or(0);
                        encode_reply_frame(op, HvStatus::Ok, &body[..n], out).unwrap_or(0)
                    }
                    None => encode_reply_frame(op, HvStatus::Fault, &[], out).unwrap_or(0),
                }
            }
            HvRequest::ConsoleWrite { bytes } => {
                let accepted = watch::vuart_push_rx(bytes) as u32;
                encode_reply_frame(op, HvStatus::Ok, &accepted.to_le_bytes(), out).unwrap_or(0)
            }
            HvRequest::TracePull { max_bytes } => {
                // Flush any partial vUART console prompt (e.g. `sh-3.2# ` without trailing `\n`)
                // before popping the trace ring so interactive shell prompts stream immediately.
                {
                    let _g = smp::SPTM_LOCK.lock();
                    // SAFETY: serialized by `SPTM_LOCK`.
                    unsafe { (&mut *SPTM.get()).flush_consoles() };
                }
                let cap = (max_bytes as usize).min(32768);
                // SAFETY: single boot-CPU RPC dispatcher owns `TRACE_PULL_SCRATCH`.
                let body = unsafe { &mut *TRACE_PULL_SCRATCH.get() };
                let popped = TRACE_RING.pop_batch(&mut body[8..8 + cap]);
                let drops = TRACE_RING.drops();
                let rem = TRACE_RING.used_bytes() as u32;
                body[0..4].copy_from_slice(&drops.to_le_bytes());
                body[4..8].copy_from_slice(&rem.to_le_bytes());
                encode_reply_frame(op, HvStatus::Ok, &body[..8 + popped], out).unwrap_or(0)
            }
            HvRequest::GuestLoad { kind, entry_hint, offset, total_len, chunk } => {
                if self.guest_state == GuestState::Running {
                    return encode_reply_frame(op, HvStatus::Busy, &[], out).unwrap_or(0);
                }
                if total_len == 0 || total_len > self.guest_arena.size {
                    return encode_reply_frame(op, HvStatus::OutOfMemory, &[], out).unwrap_or(0);
                }
                let Some(end) = offset.checked_add(chunk.len() as u64) else {
                    return encode_reply_frame(op, HvStatus::InvalidRequest, &[], out).unwrap_or(0);
                };
                if end > self.guest_arena.size {
                    return encode_reply_frame(op, HvStatus::OutOfMemory, &[], out).unwrap_or(0);
                }
                let dst_pa = self.guest_arena.base + offset;
                // SAFETY: `guest_arena` is reserved usable DRAM disjoint from apple_hv and firmware.
                unsafe { core::ptr::copy_nonoverlapping(chunk.as_ptr(), dst_pa as *mut u8, chunk.len()) };
                entry::clean_dcache(dst_pa, chunk.len());
                self.guest_loaded_len = self.guest_loaded_len.max(end);
                if end >= total_len {
                    // Flush instruction cache so freshly uploaded guest code executes cleanly.
                    // SAFETY: icache invalidation across inner shareable domain.
                    unsafe { asm!("dsb ish", "ic ialluis", "dsb ish", "isb", options(nostack)) };
                    self.guest_entry = if entry_hint != 0 {
                        entry_hint
                    } else if kind == GuestKind::RawEl1 {
                        self.guest_arena.base
                    } else {
                        self.guest_arena.base
                    };
                    self.reset_guest_el1();
                    self.guest_state = GuestState::Loaded;
                    hv_log!("[hv] guest loaded: {} bytes @ {:#x}, entry={:#x}", total_len, self.guest_arena.base, self.guest_entry);
                }
                encode_reply_frame(op, HvStatus::Ok, &[], out).unwrap_or(0)
            }
            HvRequest::GuestControl { action } => match action {
                GuestAction::Reset => {
                    smp::reset_all_cpus_per_boot(&ctx.live);
                    self.reset_guest_el1();
                    self.guest_state = GuestState::Loaded;
                    encode_reply_frame(op, HvStatus::Ok, &[], out).unwrap_or(0)
                }
                GuestAction::Start => {
                    if matches!(self.guest_state, GuestState::Loaded | GuestState::Paused) {
                        smp::SMP_STOP_ALL.store(false, Ordering::Release);
                        self.guest_state = GuestState::Running;
                        encode_reply_frame(op, HvStatus::Ok, &[], out).unwrap_or(0)
                    } else {
                        encode_reply_frame(op, HvStatus::NotReady, &[], out).unwrap_or(0)
                    }
                }
                GuestAction::Pause => {
                    if self.guest_state == GuestState::Running {
                        smp::SMP_STOP_ALL.store(true, Ordering::Release);
                        self.guest_state = GuestState::Paused;
                    }
                    {
                        let _g = smp::SPTM_LOCK.lock();
                        // SAFETY: serialized by `SPTM_LOCK`.
                        unsafe { (&mut *SPTM.get()).flush_consoles() };
                    }
                    encode_reply_frame(op, HvStatus::Ok, &[], out).unwrap_or(0)
                }
                GuestAction::DumpRegs => {
                    let mut body = [0u8; 34 * 8];
                    for (i, &v) in self.guest_frame.x.iter().enumerate() {
                        body[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
                    }
                    body[31 * 8..32 * 8].copy_from_slice(&self.guest_frame.sp_el0.to_le_bytes());
                    body[32 * 8..33 * 8].copy_from_slice(&self.guest_frame.elr_el2.to_le_bytes());
                    body[33 * 8..34 * 8].copy_from_slice(&self.guest_frame.spsr_el2.to_le_bytes());
                    encode_reply_frame(op, HvStatus::Ok, &body, out).unwrap_or(0)
                }
                GuestAction::Step => encode_reply_frame(op, HvStatus::UnsupportedOp, &[], out).unwrap_or(0),
            },
            HvRequest::JitExec { arg0, arg1, code } => {
                // Execute a short position-independent ARM64 snippet inside EL2 with cache flush.
                let scratch = self.guest_arena.base + self.guest_arena.size - 0x4000;
                if code.is_empty() || code.len() > 0x4000 || code.len() % 4 != 0 {
                    return encode_reply_frame(op, HvStatus::InvalidRequest, &[], out).unwrap_or(0);
                }
                // SAFETY: top 16 KiB page of guest_arena is RWX under EL2 Stage-1 identity map.
                unsafe { core::ptr::copy_nonoverlapping(code.as_ptr(), scratch as *mut u8, code.len()) };
                entry::clean_dcache(scratch, code.len());
                // SAFETY: icache sync before calling newly written code.
                unsafe { asm!("ic iallu", "dsb sy", "isb", options(nostack)) };
                // Arm a 2-second recovery WDT around arbitrary JitExec code so a bad snippet
                // never hangs EL2 without auto-recovering back to Stage-1!
                wdt_arm_recovery(self.wdt_reg0, 2);
                let t0 = entry::cntpct();
                // SAFETY: host-supplied ARM64 probe snippet (u64, u64) -> u64.
                let f: extern "C" fn(u64, u64) -> u64 = unsafe { core::mem::transmute(scratch as usize) };
                let ret0 = f(arg0, arg1);
                wdt_disarm_recovery(self.wdt_reg0);
                let dt_us = ((entry::cntpct().wrapping_sub(t0)).saturating_mul(1_000_000) / entry::cntfrq().max(1)) as u32;
                let rep = JitExecReply { ret0, ret1: 0, elapsed_us: dt_us };
                let mut body = [0u8; JitExecReply::WIRE_LEN];
                let n = rep.encode(&mut body).unwrap_or(0);
                encode_reply_frame(op, HvStatus::Ok, &body[..n], out).unwrap_or(0)
            }
            _ => encode_reply_frame(op, HvStatus::UnsupportedOp, &[], out).unwrap_or(0),
        }
    }

    fn reboot_now(&self) -> ! {
        if let Some(wdt) = self.wdt_reg0 {
            for (off, val) in [(0x1c, 0), (0x10, 0), (0x14, 1), (0x18, 1), (0x1c, 4), (0x10, 0)] {
                let _ = wdt.write(off, val);
            }
        }
        loop {
            // SAFETY: wait for watchdog reset.
            unsafe { asm!("wfe", options(nomem, nostack, preserves_flags)) };
        }
    }
}

/// Self-hotload: disables EL2 MMU/caches cleanly, flushes the uploaded 16 KiB ARM64 Image, and
/// jumps straight to it at `EL=2`, `MMU=off`, `x0 = fdt_pa`!
unsafe fn exec_self_kexec(staged_pa: u64, staged_len: usize, fdt_pa: u64) -> ! {
    let hdr = ImageHeader::parse(core::slice::from_raw_parts(staged_pa as *const u8, staged_len.min(64)));
    let img_size = hdr.map(|h| h.image_size as usize).unwrap_or(staged_len);
    entry::clean_invalidate_dcache(staged_pa, img_size.max(staged_len));
    // Turn off EL2 Stage-1 MMU and Stage-2 VM so the next EL2 image starts identically to Stage-1 v15.
    asm!(
        "msr daifset, #0xf",
        "mrs x9, hcr_el2",
        "bic x9, x9, #1",          // clear VM
        "msr hcr_el2, x9",
        "mrs x9, sctlr_el2",
        "bic x9, x9, #1",          // clear M
        "bic x9, x9, #(1 << 2)",   // clear C
        "msr sctlr_el2, x9",
        "dsb sy",
        "ic iallu",
        "dsb sy",
        "isb",
        "br x4",
        in("x0") fdt_pa,
        in("x1") 0u64,
        in("x2") 0u64,
        in("x3") 0u64,
        in("x4") staged_pa,
        options(noreturn),
    );
}

fn find_usb_dfu_from_fdt(dtb: &DtbView<'_>, chip_id: u16) -> Option<UsbHwConfig> {
    let node = dtb.find_node(|n| n.is_compatible("makepad,apple-usb-drd"))?;
    let dwc3 = node.reg_by_name("dwc3").or_else(|| node.reg(0)).map(|(base, size)| DtbMemRegion { base, size })?;
    let dart_llt = node.reg_by_name("dart").or_else(|| node.reg(1)).map(|(base, size)| DtbMemRegion { base, size })?;
    let dart_blk = node.reg_by_name("dart-blk").or_else(|| node.reg(2)).map(|(base, size)| DtbMemRegion { base, size });
    let sid_mask = node
        .prop("apple,dart-sid-mask")
        .and_then(|p| p.as_u32())
        .or_else(|| node.prop("apple,dart-sid").and_then(|p| p.as_u32()).and_then(|s| 1u32.checked_shl(s)))
        .unwrap_or(1);
    let iova_base = node.prop("apple,dart-vm-base").and_then(|p| p.as_u64()).unwrap_or(0);

    Some(UsbHwConfig {
        dwc3,
        dart_llt,
        dart_blk,
        sid_mask,
        iova_base,
        chip_id,
        ap_wdt_ok: true,
        kexec_staging: None,
        guest_blob_staging: None,
    })
}

fn find_wdt_reg0(dtb: &DtbView<'_>) -> Option<MmioWin> {
    let node = dtb.find_node(|n| n.is_compatible("apple,wdt"))?;
    let (base, size) = node.reg(0)?;
    Some(MmioWin { base, size: size.max(0x40) })
}

fn pick_free_span(dram: DtbMemRegion, reserved: &[DtbMemRegion], size: u64) -> Option<DtbMemRegion> {
    let align = 0x200_0000u64; // 32 MiB aligned for clean Stage-2 block boundaries
    let mut cur = (dram.base + 0x400_0000).next_multiple_of(align);
    let end = dram.base.checked_add(dram.size)?;
    while cur.checked_add(size).is_some_and(|e| e <= end) {
        let stop = cur + size;
        let hit = reserved
            .iter()
            .filter(|r| r.size != 0 && r.base < stop && cur < r.base.saturating_add(r.size))
            .map(|r| r.base.saturating_add(r.size))
            .max();
        if let Some(after) = hit {
            cur = after.next_multiple_of(align);
        } else {
            return Some(DtbMemRegion { base: cur, size });
        }
    }
    None
}

#[no_mangle]
pub extern "C" fn hv_el2_unexpected_exception(slot: u64, esr: u64, elr: u64, far: u64) {
    hv_log!("[hv] FATAL EL2 exception slot={slot} esr={esr:#x} elr={elr:#x} far={far:#x}");
    let wdt_pa = WDT_REG0_PA.load(Ordering::Relaxed);
    if wdt_pa != 0 {
        wdt_arm_recovery(Some(MmioWin { base: wdt_pa, size: 0x40 }), 2);
    }
}

fn read_isr_el1() -> u64 {
    let v: u64;
    // SAFETY: read-only interrupt status register.
    unsafe { asm!("mrs {}, isr_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

#[no_mangle]
pub extern "C" fn hv_main(fdt_pa: u64, hv_base: u64, hv_end: u64) -> ! {
    let isr0 = read_isr_el1();
    // Parse the FDT handed by Stage-1 v15 (before enabling EL2 MMU: flat PA access).
    // SAFETY: Stage-1 v15 places a validated FDT v17 <= 2 MiB at `fdt_pa`.
    let fdt_head = unsafe { core::slice::from_raw_parts(fdt_pa as *const u8, 40) };
    let fdt_total = u32::from_be_bytes([fdt_head[4], fdt_head[5], fdt_head[6], fdt_head[7]]) as usize;
    let fdt_bytes = unsafe { core::slice::from_raw_parts(fdt_pa as *const u8, fdt_total.min(2 << 20)) };
    let Ok(dtb) = DtbView::parse(fdt_bytes) else {
        loop {
            unsafe { asm!("wfe", options(nomem, nostack, preserves_flags)) };
        }
    };
    let info = ApplePlatformInfo::from_dtb(&dtb);
    let dram = info
        .as_ref()
        .and_then(|i| i.memory.as_slice().first().copied())
        .unwrap_or(DtbMemRegion { base: 0x100_0000_0000, size: 0x4_0000_0000 });
    let chip_id = dtb
        .all_compatibles()
        .find_map(|c| c.strip_prefix("apple,t").and_then(|s| u16::from_str_radix(s, 16).ok()))
        .unwrap_or(0x8132);
    let stage1_sec_entry_pa = dtb
        .find_node(|n| n.name == "chosen")
        .and_then(|n| n.prop("makepad,stage1-secondary-entry-pa"))
        .and_then(|p| p.as_u64())
        .unwrap_or(0);
    let stage1_sec_park_pa = dtb
        .find_node(|n| n.name == "chosen")
        .and_then(|n| n.prop("makepad,stage1-secondary-park-pa"))
        .and_then(|p| p.as_u64())
        .unwrap_or(0);

    // Map full physical DRAM container (rounding down to 1 GiB boundary & up by 512 MiB for carveouts/FB)
    // plus Apple M1-M5 MMIO including M4 PCIe ECAM/BAR apertures (`0x1_0000_0000..0x20_0000_0000` on M4,
    // clamped below `dram_lo` for M1/M2 where DRAM starts at `0x8_0000_0000`).
    let dram_lo = dram.base & !0x3fff_ffff;
    let dram_hi = dram.base.saturating_add(dram.size).saturating_add(0x2000_0000).next_multiple_of(0x200_0000);
    let full_dram = [DtbMemRegion { base: dram_lo, size: dram_hi.saturating_sub(dram_lo) }];
    let mmio_end = dram_lo.min(0x20_0000_0000);
    let mmio_all = [DtbMemRegion { base: 0x1_0000_0000, size: mmio_end.saturating_sub(0x1_0000_0000) }];
    let dram_slice = full_dram;

    // Arm a 20-second recovery watchdog BEFORE enabling EL2 Stage-1 MMU or touching USB-C so
    // any early bug auto-recovers back to Stage-1 v15 with zero physical power cycles!
    let wdt_reg0 = find_wdt_reg0(&dtb);
    if let Some(w) = wdt_reg0 {
        WDT_REG0_PA.store(w.base, Ordering::Relaxed);
    }
    wdt_arm_recovery(wdt_reg0, 20);

    // Enable EL2 Stage-1 identity MMU (VHE E2H=1, caches ON!).
    // SAFETY: single boot CPU at EL2.
    let s1_pool = unsafe { &mut *S1_POOL.get() };
    let mmu_cfg = mmu_el2::enable_el2_stage1_identity(s1_pool, &dram_slice, &mmio_all);

    hv_log!(
        "[hv] MakepadOS apple_hv EL2 online: chip={:#06x} hv={:#x}..{:#x} dram={:#x}+{:#x} s1_sec=({:#x},{:#x})",
        chip_id,
        hv_base,
        hv_end,
        dram.base,
        dram.size,
        stage1_sec_entry_pa,
        stage1_sec_park_pa
    );

    // Discover live AppleBootArgs + firmware ADT (chip-generic M1–M5) and zero SAPT on M4+!
    // SAFETY: single boot CPU at EL2.
    let ctx = unsafe { &mut *TRAP_CTX.get() };
    let isr1 = read_isr_el1();
    let live_ok = adt_live::discover_live_platform(info.as_ref(), dram, chip_id, &mut ctx.live);
    let isr2 = read_isr_el1();
    let sapt_ok = if live_ok {
        ctx.live.flush_firmware_pt_regions();
        ctx.live.zero_sapt()
    } else {
        false
    };
    let isr3 = read_isr_el1();
    hv_log!(
        "[hv] live ADT={} isr=({:#x},{:#x},{:#x},{:#x}) adt={:#x}+{}B cpus={} darts={} sapt_zeroed={} uart0={:?}",
        live_ok,
        isr0,
        isr1,
        isr2,
        isr3,
        ctx.live.adt_pa,
        ctx.live.adt_len,
        ctx.live.cpu_count,
        ctx.live.dart_count,
        sapt_ok,
        ctx.live.uart0.map(|r| r.base),
    );

    // Reserve disjoint DRAM spans:
    // - collect ALL reserved regions + apple_hv + fdt + kexec_staging, then pick a large
    //   completely disjoint 32 MiB-aligned guest managed DRAM span (up to 4 GiB) that NEVER
    //   overlaps apple_hv, Stage-1, USB DMA, or firmware carveouts!
    let mut reserved = [DtbMemRegion::default(); 72];
    let mut rlen = 0usize;
    if let Some(ref i) = info {
        for &r in i.reserved_memory.as_slice() {
            if r.size != 0 && rlen < 64 {
                reserved[rlen] = r;
                rlen += 1;
            }
        }
    }
    reserved[rlen] = DtbMemRegion { base: hv_base, size: hv_end - hv_base };
    rlen += 1;
    reserved[rlen] = DtbMemRegion { base: fdt_pa, size: (fdt_total as u64).next_multiple_of(0x4000) };
    rlen += 1;
    let kexec_staging = pick_free_span(dram, &reserved[..rlen], 0x0100_0000);
    if let Some(ks) = kexec_staging {
        reserved[rlen] = ks;
        rlen += 1;
    }

    // Pick the largest contiguous 32 MiB-aligned free span (trying 4 GiB, 2 GiB, 1 GiB, 512 MiB).
    let guest_span = [0x1_0000_0000u64, 0x8000_0000, 0x4000_0000, 0x2000_0000]
        .into_iter()
        .find_map(|sz| pick_free_span(dram, &reserved[..rlen], sz))
        .unwrap_or(DtbMemRegion { base: dram.base.next_multiple_of(0x200_0000) + 0x2000_0000, size: 0x2000_0000 });
    let guest_managed_start = guest_span.base;
    let guest_managed_end = guest_span.base + guest_span.size;
    // Landing byte 4096 of any `MKXN` bundle directly at `kernel_phys_base = guest_managed_start + 0x20_0000`!
    let guest_blob_staging = Some(DtbMemRegion {
        base: guest_managed_start + 0x0020_0000 - (XNU_BUNDLE_HDR_LEN as u64),
        size: 0x0fc0_0000,
    });
    let guest_arena = DtbMemRegion {
        base: guest_managed_start + 0x0020_0000,
        size: 0x0400_0000,
    };

    // Bring up MAKEPAD1 USB-C FIRST so we ALWAYS have live control & zero-reboot self-hotload.
    let mut usb_cfg = find_usb_dfu_from_fdt(&dtb, chip_id);
    if let Some(ref mut c) = usb_cfg {
        c.kexec_staging = kexec_staging;
        c.guest_blob_staging = guest_blob_staging;
    }
    let shielded_usb_mmio = usb_cfg.as_ref().map(|c| [c.dwc3, c.dart_llt, c.dart_blk.unwrap_or_default()]);
    let mut usb = usb_cfg.and_then(|c| match HvUsb::start(c) {
        Ok(u) => {
            hv_log!("[hv] MAKEPAD1 USB-C EL2 console & RPC active");
            Some(u)
        }
        Err(e) => {
            hv_log!("[hv] USB-C start failed: {e}");
            None
        }
    });

    // Initialize Stage-2 guest MMU shielding apple_hv's own RAM + USB-C DMA + all dynamic safety shields!
    let mut shielded_ram = [DtbMemRegion::default(); 4];
    let mut sram_n = 0usize;
    shielded_ram[sram_n] = DtbMemRegion { base: hv_base, size: hv_end - hv_base };
    sram_n += 1;
    if let Some(ks) = kexec_staging {
        shielded_ram[sram_n] = ks;
        sram_n += 1;
    }
    if let Some(ref u) = usb {
        for r in u.dma_regions() {
            if sram_n < 4 {
                shielded_ram[sram_n] = r;
                sram_n += 1;
            }
        }
    }
    let mut shielded_mmio = [DtbMemRegion::default(); 36];
    let mut smmio_n = 0usize;
    let mut push_mmio = |r: DtbMemRegion| {
        if r.size == 0 || smmio_n >= shielded_mmio.len() {
            return;
        }
        if shielded_mmio[..smmio_n].iter().any(|x| x.base == r.base && x.size == r.size) {
            return;
        }
        shielded_mmio[smmio_n] = r;
        smmio_n += 1;
    };
    if let Some(regs) = shielded_usb_mmio {
        for r in regs {
            push_mmio(r);
        }
    }
    if live_ok {
        for i in 0..ctx.live.shield_mmio_len {
            push_mmio(ctx.live.shield_mmio[i]);
        }
    } else if chip_id == 0x8132 {
        for r in [
            DtbMemRegion { base: 0x3_ad11_8000, size: 0x4000 },
            DtbMemRegion { base: 0x3_aa60_0000, size: 0x88000 },
            DtbMemRegion { base: 0x3_aa05_0000, size: 0x60000 },
        ] {
            push_mmio(r);
        }
    }
    match mmu_el2::init_stage2(
        &mut ctx.pool,
        &dram_slice,
        &mmio_all,
        &shielded_ram[..sram_n],
        &shielded_mmio[..smmio_n],
    ) {
        Ok(s2) => {
            ctx.s2 = Some(s2);
            let mut sys_id: u16 = 0xff00;
            // 1. Permanent RAZ_WI shields (USB-C Port 0, QSPI/SPI-NOR, SEP, InvalidateHmac).
            for &r in &shielded_mmio[..smmio_n] {
                let _ = ctx.watches.add(
                    &s2,
                    &mut ctx.pool,
                    WatchSpec {
                        id: sys_id,
                        flags: watch_flags::RAZ_WI,
                        pa_base: r.base,
                        len: r.size,
                        dump_len: 0,
                        mask: 0,
                        match_val: 0,
                    },
                );
                sys_id = sys_id.wrapping_add(1);
            }
            // 2. Dynamic Port-0 PMGR PS write-shields (allow 0xf power-ON, block power-down/reset
            //    and synthesize ACTUAL==TARGET on read so ApplePMGR never hangs polling).
            for i in 0..ctx.live.port0_pmgr_ps_len {
                let pa = ctx.live.port0_pmgr_ps[i];
                let _ = ctx.watches.add(
                    &s2,
                    &mut ctx.pool,
                    WatchSpec {
                        id: sys_id,
                        flags: watch_flags::PMGR_PS_GUARD,
                        pa_base: pa,
                        len: 4,
                        dump_len: 0,
                        mask: 0,
                        match_val: 0,
                    },
                );
                sys_id = sys_id.wrapping_add(1);
            }
            // 3. Dynamic CPU/CPM Power Register shadow guards (spec §4.1.2).
            for i in 0..ctx.live.power_guards_len {
                let pa = ctx.live.power_guards[i];
                let _ = ctx.watches.add(
                    &s2,
                    &mut ctx.pool,
                    WatchSpec {
                        id: sys_id,
                        flags: watch_flags::SHADOW_REG,
                        pa_base: pa,
                        len: 0x4000,
                        dump_len: 0,
                        mask: 0,
                        match_val: 0,
                    },
                );
                sys_id = sys_id.wrapping_add(1);
            }
            // 3b. Narrow AES key-disable / `InvalidateHmac` write-guard (`+0x00..+0x4c`, spec §9.6.3):
            //     read-through-on-miss + write-shadow so `minipmgr` sharing the same 16 KiB page
            //     passes through transparently while `InvalidateHmac` (`+0x3c`) can never be tripped!
            if let Some(aes_pa) = ctx.live.aes_hmac_guard {
                let _ = ctx.watches.add(
                    &s2,
                    &mut ctx.pool,
                    WatchSpec {
                        id: sys_id,
                        flags: watch_flags::SHADOW_REG,
                        pa_base: aes_pa,
                        len: 0x4c,
                        dump_len: 0,
                        mask: 0,
                        match_val: 0,
                    },
                );
                sys_id = sys_id.wrapping_add(1);
            }
            // 4. Samsung S5L vUART hook on `/arm-io/uart0` so XNU `serial=3` streams live over USB-C!
            let mut vuart_watch_ok = false;
            if let Some(u0) = ctx.live.uart0 {
                vuart_watch_ok = ctx.watches.add(
                    &s2,
                    &mut ctx.pool,
                    WatchSpec {
                        id: sys_id,
                        flags: watch_flags::VUART_S5L,
                        pa_base: u0.base,
                        len: u0.size.max(0x4000),
                        dump_len: 0,
                        mask: 0,
                        match_val: 0,
                    },
                );
                sys_id = sys_id.wrapping_add(1);
            }
            // 5. PMGR `CPU_START` hook (`0x3_8073_4000` on t8132, spec §9.6.4): intercepts guest
            //    secondary CPU launches and dispatches our parked EL2 secondaries into guest EL1!
            if ctx.live.cpu_start_base != 0 {
                let _ = ctx.watches.add(
                    &s2,
                    &mut ctx.pool,
                    WatchSpec {
                        id: sys_id,
                        flags: watch_flags::CPU_START,
                        pa_base: ctx.live.cpu_start_base,
                        len: 0x4000,
                        dump_len: 0,
                        mask: 0,
                        match_val: 0,
                    },
                );
                sys_id = sys_id.wrapping_add(1);
            }
            // 6. Permanent Stage-2 ANS3 NVMe Read-Only Doorbell Guards (spec §9.8):
            //    intercepts linear SQ doorbells (`+0x24908..+0x24914`) and legacy SQ doorbells
            //    (`+0x1000..+0x100c`) on both main BAR and secure queue BAR so zero-DMA / Admin /
            //    Apple vendor mutators can NEVER reach NAND across any namespace!
            if ctx.live.ans_main_bar != 0 {
                let main_bar = ctx.live.ans_main_bar;
                let qbar = ctx.live.ans_queue_bar;
                let guards = [
                    (main_bar + makepad_os_apple_core::xnu_patch::nvme_ro::ANS3_LINEAR_SQ_CTRL_OFF, 12u64),
                    (main_bar + makepad_os_apple_core::xnu_patch::nvme_ro::ANS3_LEGACY_ASQ_DB_OFF, 12u64),
                    (
                        if qbar != 0 && qbar != main_bar {
                            qbar + makepad_os_apple_core::xnu_patch::nvme_ro::ANS3_LEGACY_ASQ_DB_OFF
                        } else {
                            0
                        },
                        12u64,
                    ),
                ];
                for (pa, len) in guards {
                    if pa == 0 {
                        continue;
                    }
                    let _ = ctx.watches.add(
                        &s2,
                        &mut ctx.pool,
                        WatchSpec {
                            id: sys_id,
                            flags: watch_flags::NVME_RO_GUARD,
                            pa_base: pa,
                            len,
                            dump_len: 0,
                            mask: 0,
                            match_val: 0,
                        },
                    );
                    sys_id = sys_id.wrapping_add(1);
                }
            }
            let vuart_desc = ctx.live.uart0.and_then(|u0| s2.raw_leaf_desc(&ctx.pool, u0.base)).unwrap_or(0);
            mmu_el2::enable_hcr_guest_vm(true, true);
            let (hcr_now, vtcr_now, vttbr_now): (u64, u64, u64);
            // SAFETY: invalidate all Stage-1+2 TLB entries once HCR_EL2.VM=1 is active, and read back control regs.
            unsafe {
                asm!(
                    "dsb ish",
                    "tlbi vmalls12e1is",
                    "dsb ish",
                    "isb",
                    "mrs {hcr}, hcr_el2",
                    "mrs {vtcr}, vtcr_el2",
                    "mrs {vttbr}, vttbr_el2",
                    hcr = out(reg) hcr_now,
                    vtcr = out(reg) vtcr_now,
                    vttbr = out(reg) vttbr_now,
                    options(nostack),
                );
            }
            hv_log!(
                "[hv] Stage-2 16K MMU ready ({} sys shields, vuart={} ph={:#x} l3={:#x} hcr={:#x} vtcr={:#x} vttbr={:#x}), guest_dram={:#x}..{:#x}",
                ctx.watches.count(),
                vuart_watch_ok,
                ctx.live.uart0_phandle,
                vuart_desc,
                hcr_now,
                vtcr_now,
                vttbr_now,
                guest_managed_start,
                guest_managed_end
            );
        }
        Err(e) => {
            hv_log!("[hv] Stage-2 init failed: {e:?}");
        }
    }

    // Bring all physical secondary CPUs online into EL2 (parked in `wfe` waiting for guest `CPU_START`).
    if let Some(cfg) = mmu_cfg {
        let _ = smp::wake_secondaries_at_boot(
            &ctx.live,
            cfg,
            hv_base,
            hv_end,
            stage1_sec_entry_pa,
            stage1_sec_park_pa,
        );
    }

    // Fail-closed NVMe write-block before any guest ever runs.
    // SAFETY: single boot-CPU EL2 init before main loop.
    unsafe { (&mut *SPTM.get()).nvme_write_block = true };

    let mut state = HvState {
        chip_id: u32::from(chip_id),
        boot_cpu: ctx.live.boot_cpu_idx,
        fdt_pa,
        guest_arena,
        guest_managed_start,
        guest_managed_end,
        guest_state: GuestState::None,
        guest_entry: 0,
        guest_loaded_len: 0,
        guest_frame: GuestFrame::ZERO,
        wdt_reg0,
    };
    let mut wdt_armed = true;

    // Main EL2 loop: continuously services USB-C RPC + time-slices guest execution cleanly.
    loop {
        if let Some(u) = usb.as_mut() {
            let _ = u.poll(&mut |req, out| state.dispatch_rpc(req, out));
            if wdt_armed && u.configured() {
                wdt_disarm_recovery(state.wdt_reg0);
                wdt_armed = false;
                hv_log!("[hv] USB host enumerated; recovery watchdog disarmed");
            }
            if u.reboot_requested {
                u.quiesce();
                state.reboot_now();
            }
            if let Some((pa, len)) = u.kexec_ready.take() {
                hv_log!("[hv] self-hotloading {} bytes @ {pa:#x}", len);
                wdt_arm_recovery(state.wdt_reg0, 20);
                // SAFETY: boot CPU reads immutable `live` map to park all EL2 secondaries safely.
                let live_ref = unsafe { &(*TRAP_CTX.get()).live };
                smp::park_secondaries_for_kexec(live_ref);
                u.quiesce();
                // SAFETY: staged image validated by OTA SHA-256 and USB DMA quiesced.
                unsafe { exec_self_kexec(pa, len, state.fdt_pa) };
            }
            if let Some((pa, len)) = u.guest_blob_ready.take() {
                entry::clean_dcache(pa, len);
                // SAFETY: guest blob validated by SHA-256 inside guest staging DRAM.
                let magic = unsafe { core::slice::from_raw_parts(pa as *const u8, 4) };
                if magic == XNU_BUNDLE_MAGIC {
                    // Arm a 5-second recovery WDT around `prepare_xnu_boot` so any setup fault
                    // auto-recovers cleanly back to Stage-1 v16 without requiring a power cycle.
                    wdt_arm_recovery(state.wdt_reg0, 5);
                    // SAFETY: single boot-CPU EL2 owner.
                    let ctx_mut = unsafe { &mut *TRAP_CTX.get() };
                    ctx_mut.reset_guest_per_boot();
                    let prep = sptm::prepare_xnu_boot(
                        &ctx_mut.live,
                        state.guest_managed_start,
                        state.guest_managed_end,
                        pa,
                        len,
                        &mut state.guest_frame,
                    );
                    wdt_disarm_recovery(state.wdt_reg0);
                    match prep {
                        Ok(entry_va) => {
                            state.guest_entry = entry_va;
                            state.guest_loaded_len = len as u64;
                            state.guest_state = GuestState::Loaded;
                        }
                        Err(e) => {
                            state.guest_state = GuestState::None;
                            hv_log!("[hv] XNU prepare failed: {e}");
                        }
                    }
                } else {
                    state.guest_entry = pa;
                    state.guest_loaded_len = len as u64;
                    state.reset_guest_el1();
                    state.guest_state = GuestState::Loaded;
                    hv_log!("[hv] raw guest blob ready: {} bytes @ {pa:#x}", len);
                }
            }
        }

        if state.guest_state == GuestState::Running {
            watch::begin_guest_slice_us_cpu(state.boot_cpu, 2_000); // 2 ms slice -> USB-C stays responsive at 500 Hz!
            // SAFETY: guest_frame and Stage-2 tables are initialized and valid.
            let exit = unsafe { entry::hv_enter_guest(&mut state.guest_frame, state.boot_cpu as u64) };
            watch::end_guest_slice_cpu(state.boot_cpu);
            match exit {
                EXIT_YIELD_POLL => {}
                EXIT_HVC_STOP => {
                    smp::SMP_STOP_ALL.store(true, Ordering::Release);
                    {
                        let _g = smp::SPTM_LOCK.lock();
                        // SAFETY: serialized by `SPTM_LOCK`.
                        unsafe { (&mut *SPTM.get()).flush_consoles() };
                    }
                    state.guest_state = GuestState::Paused;
                    hv_log!("[hv] guest paused via HVC at pc={:#x}", state.guest_frame.elr_el2);
                }
                EXIT_FAULT_PAUSED | _ => {
                    smp::SMP_STOP_ALL.store(true, Ordering::Release);
                    {
                        let _g = smp::SPTM_LOCK.lock();
                        // SAFETY: serialized by `SPTM_LOCK`.
                        unsafe { (&mut *SPTM.get()).flush_consoles() };
                    }
                    state.guest_state = GuestState::Faulted;
                    hv_log!(
                        "[hv] guest faulted: pc={:#x} esr={:#x} far={:#x} hpfar={:#x}",
                        state.guest_frame.elr_el2,
                        state.guest_frame.esr_el2,
                        state.guest_frame.far_el2,
                        state.guest_frame.hpfar_el2
                    );
                }
            }
        } else {
            core::hint::spin_loop();
        }
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    hv_log!("[hv] PANIC in EL2");
    let wdt_pa = WDT_REG0_PA.load(Ordering::Relaxed);
    if wdt_pa != 0 {
        wdt_arm_recovery(Some(MmioWin { base: wdt_pa, size: 0x40 }), 2);
    }
    loop {
        // SAFETY: halt on panic until WDT resets cleanly to Stage-1.
        unsafe { asm!("wfe", options(nomem, nostack, preserves_flags)) };
    }
}
