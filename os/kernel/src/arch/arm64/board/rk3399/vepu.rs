//! The RK3399's hardware H.264 encoder for the resident image: this file owns the VPU's power,
//! registers and buffers, and `rk3399_vepu` the encoding. The PAL's `h264_encoder_id` and
//! `h264_encode_dma` end here.
//!
//! The encoder is brought up and probed on a thread of its own while the kernel boots: should an
//! access stall the bus after all, that boot counts as failed, and safe mode leaves the encoder
//! alone. `mkp_vepu=0` in the boot arguments does too.
//!
//! The thread that encodes sleeps on the encoder's interrupt for the 30 ms or so a picture takes
//! (polled at 1 ms without the line). It takes the engine out of its slot, so no lock is held
//! while it sleeps.

use super::{
    dho900_hw::{DeviceLine, KernelClock, KernelDmaBuf, KernelMmio, SleepClock},
    dwc3_usb::has_arg,
    irq,
    pal_arm64,
    rk3399_boot::{pmu_power_up_and_unidle, soc_mmio},
    sched_arm64::{self, KMutex},
};
use alloc::boxed::Box;
use core::{fmt, sync::atomic::{AtomicBool, AtomicU32, Ordering}};
use makepad_os_core::{abi::{H264EncodeRequest, BOOT_FLAG_H264_ENCODER}, drv::{irq::Progress, resources::Generation, Clock, DmaAlloc, Mmio}, dtb::DtbView, hal::HalError, lockdep::rank};
use makepad_os_usb_class::rk3399::{soc::pmu, vepu::{self, regs, Board, Request, Vepu, VepuError, VPU_BASE}};

const EIO: i32 = 5;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;

/// Failed pictures in a row after which the encoder is given up until the next boot.
const MAX_FAILURES: u32 = 16;
/// A running picture may finish before a handoff; at 1080 rows one takes about 34 ms.
const HANDOFF_NS: u64 = 40_000_000;

/// SPI 114 (INTID 146), level high: `docs/hw-specs/rk3399-vepu-rga2.md` sections 1.1 and 3.6.
pub(super) static LINE: DeviceLine = DeviceLine::new("vepu", "ff650000", 114, vepu_irq);
/// swreg109, status and interrupt.
const STATUS: u32 = 4 * regs::STATUS as u32;
/// The wait between two looks at the status without the line, in the encoder's completion loop.
const POLL_NS: u64 = 1_000_000;
/// With it: a picture's whole deadline. A slice that ends within a picture (30 ms or so) wakes
/// the thread for nothing.
const SLICE_NS: u64 = 100_000_000;

/// The status bits are the encoder's to read and clear, and it clears them before the next
/// wait unmasks the line, so the line is masked at the interrupt controller.
#[cfg_attr(relax, makepad::irq_context)]
fn vepu_irq(_: Generation) -> Progress {
    irq::mask_line(LINE.intid());
    LINE.fire();
    Progress::Useful(1)
}

/// The encoder's clock: its millisecond waits are the ones for a picture to finish, and end at
/// the interrupt.
struct PictureClock;

impl Clock for PictureClock {
    fn now_ns(&self) -> u64 { SleepClock.now_ns() }
    fn wait(&self, ns: u64) {
        if ns != POLL_NS || !LINE.can_park() { return SleepClock.wait(ns); }
        let vpu = KernelMmio::new(VPU_BASE);
        LINE.park(SLICE_NS, || irq::unmask_line(LINE.intid()), || vpu.r32(STATUS) & regs::STATUS_RAISED != 0);
    }
}

struct Power;

impl Board for Power {
    fn power_up(&mut self) -> bool {
        let io = soc_mmio();
        let before = pmu::vcodec_state(&io);
        let up = pmu::vcodec_prepare_with(&io, pmu_power_up_and_unidle);
        if up {
            POWERED.store(true, Ordering::Release);
        } else {
            kprintln!("[vepu] not reachable: {}, was {}", pmu::vcodec_state(&io), before);
        }
        up
    }
    fn reset(&mut self) -> bool {
        pmu::vcodec_reset(&soc_mmio())
    }
    fn log(&self, line: fmt::Arguments<'_>) {
        kprintln!("{}", line);
    }
}

struct Frames;

impl DmaAlloc for Frames {
    type Buf = KernelDmaBuf;
    fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<KernelDmaBuf, HalError> {
        // Every `KernelDmaBuf` is below 4 GiB, and uncached: the VPU does not snoop.
        KernelDmaBuf::alloc(bytes, 1).ok_or(HalError::OutOfMemory)
    }
    fn free(&mut self, buf: KernelDmaBuf) {
        buf.free();
    }
}

struct Engine {
    vepu: Vepu<KernelMmio, Frames, PictureClock, Power>,
    failures: u32,
}

enum Slot {
    /// This board or boot has no use for the encoder, or it failed for good.
    Off,
    Untried,
    /// A thread brings the engine up, or encodes with it.
    Taken,
    Ready(Box<Engine>),
}

static SLOT: KMutex<Slot, { rank::KMUTEX_HW_BUS }> = KMutex::new(Slot::Off);
/// The working encoder's identity word, else 0.
static IDENTITY: AtomicU32 = AtomicU32::new(0);
/// The block's registers have been made reachable, so a handoff must stop it.
static POWERED: AtomicBool = AtomicBool::new(false);

/// At boot: offers the encoder to the resident image and starts its probe.
pub(super) fn start(dtb: &DtbView, safe_mode: bool) {
    if dtb.find_node(|n| n.is_compatible("rockchip,rk3399-vpu")).is_none() {
        return;
    }
    if safe_mode || has_arg(dtb, "mkp_vepu=0") {
        kprintln!("[vepu] left off ({})", if safe_mode { "safe mode" } else { "mkp_vepu=0" });
        return;
    }
    *SLOT.lock() = Slot::Untried;
    pal_arm64::or_boot_flags(BOOT_FLAG_H264_ENCODER);
    // Without a thread the first `identity` call probes.
    let _ = sched_arm64::spawn_kernel_thread(probe, core::ptr::null_mut(), sched_arm64::off_boot_core());
}

extern "C" fn probe(_: *mut u8) {
    identity();
}

/// The encoder's identity word, or 0 while there is none that works.
pub(in crate::arch::arm64) fn identity() -> u32 {
    let known = IDENTITY.load(Ordering::Acquire);
    if known != 0 { return known; }
    {
        let mut slot = SLOT.lock();
        if !matches!(*slot, Slot::Untried) { return 0; }
        *slot = Slot::Taken;
    }
    let mut vepu = Vepu::new(KernelMmio::new(VPU_BASE), Frames, PictureClock, Power);
    match vepu.bring_up() {
        Ok(id) => {
            *SLOT.lock() = Slot::Ready(Box::new(Engine { vepu, failures: 0 }));
            IDENTITY.store(id, Ordering::Release);
            id
        }
        Err(_) => {
            *SLOT.lock() = Slot::Off;
            0
        }
    }
}

/// Codes the picture at `req.dma`, whose allocation goes on for `len` bytes from there. The
/// stream's length and whether it is an IDR, or a negative errno.
pub(in crate::arch::arm64) fn encode(req: &H264EncodeRequest, len: u64, cap: usize, emit: &mut dyn FnMut(usize, &[u8]) -> bool) -> Result<(usize, bool), i32> {
    if identity() == 0 { return Err(-ENODEV); }
    let mut engine = {
        let mut slot = SLOT.lock();
        match core::mem::replace(&mut *slot, Slot::Taken) {
            Slot::Ready(engine) => engine,
            Slot::Taken => return Err(-EAGAIN),
            other => {
                *slot = other;
                return Err(-ENODEV);
            }
        }
    };
    let picture = Request {
        bus: req.dma, len, stride_bytes: req.stride_bytes, width: req.width, height: req.height,
        kbps: req.kbps, force_key: req.force_key != 0,
    };
    // SAFETY: a barrier only: the picture's last writes are complete before the engine reads it.
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
    let done = engine.vepu.encode(&picture, cap, emit);
    // A caller's mistake says nothing about the hardware.
    let hardware_failed = !matches!(done, Ok(_) | Err(VepuError::BadPicture(_) | VepuError::Output | VepuError::NoMemory));
    engine.failures = if hardware_failed { engine.failures + 1 } else { 0 };
    let next = if engine.vepu.is_dead() || engine.failures >= MAX_FAILURES {
        IDENTITY.store(0, Ordering::Release);
        kprintln!("[vepu] off after {} failed pictures in a row", engine.failures);
        // Dropping the engine frees its buffers, unless the hardware could not be stopped.
        drop(engine);
        Slot::Off
    } else {
        Slot::Ready(engine)
    };
    *SLOT.lock() = next;
    done.map(|e| (e.bytes, e.key)).map_err(|e| match e {
        VepuError::BadPicture(_) => -EINVAL,
        VepuError::NoMemory => -ENOMEM,
        VepuError::Output => -ENOSPC,
        VepuError::Unreachable | VepuError::Mmu | VepuError::Probe | VepuError::Dead => -ENODEV,
        _ => -EIO,
    })
}

/// Stops the encoder's DMA for a kexec or reset, on the one core left running: no locks. True
/// when it is stopped, or never ran.
pub(super) fn quiesce() -> bool {
    if !POWERED.load(Ordering::Acquire) { return true; }
    let io = soc_mmio();
    // A thread parked inside a reset pulse left the block held in reset.
    if !pmu::vcodec_reachable(&io) && !pmu::vcodec_reset(&io) { return false; }
    let vpu = KernelMmio::new(VPU_BASE);
    vepu::quiesce(&vpu, &KernelClock, HANDOFF_NS) || (pmu::vcodec_reset(&io) && vepu::quiesce(&vpu, &KernelClock, 0))
}
