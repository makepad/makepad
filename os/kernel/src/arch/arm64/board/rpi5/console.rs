//! Early UART, retained log and firmware scanout share one drain. The
//! scheduler can drain pending UART bytes without waiting for FIFO space.
use super::{crash_ring::CrashRing, fb_console::Console, uart_pl011::Pl011};
use crate::arch::arm64::{boot_prof, entry, mmu, pal_arm64, sched_arm64, timer, Arm64};
use core::{arch::asm, fmt::{self, Write}, sync::atomic::{AtomicBool, Ordering}};
use makepad_os_core::{
    abi::FramebufferInfo, console_ring::LockFreeConsoleRing, hal::Arch,
    drv::PhysMmio, dtb::DtbFramebuffer, lockdep, sync::IrqSpinLock,
};

type Uart = Pl011<PhysMmio>;
static UART: IrqSpinLock<Option<Uart>, Arm64> = IrqSpinLock::new(None);
static TX: LockFreeConsoleRing = LockFreeConsoleRing::new();
static LOG: LockFreeConsoleRing = LockFreeConsoleRing::new();
static RING: IrqSpinLock<Option<CrashRing<'static>>, Arm64> = IrqSpinLock::new(None);
static SCREEN: IrqSpinLock<Option<Console<'static>>, Arm64> = IrqSpinLock::new(None);
static DISPLAY: IrqSpinLock<Option<(FramebufferInfo, u64)>, Arm64> = IrqSpinLock::new(None);
static PANIC: AtomicBool = AtomicBool::new(false);

pub(super) fn set_uart(uart: Uart) { *UART.lock() = Some(uart); }

pub(super) fn set_ring(ring: CrashRing<'static>) {
    *RING.lock() = Some(ring);
}

pub(super) fn set_screen(fb: DtbFramebuffer, pixels: &'static mut [u8], replay: bool) {
    // Only 32-bit scanout can be passed through the current PAL ABI.
    if fb.bpp == 32 {
        let info = FramebufferInfo { present: 1, format: fb.format as u32, phys_base: fb.phys_base,
            size: pixels.len() as u64, width: fb.width, height: fb.height,
            stride_pixels: fb.stride_bytes / 4, bpp: fb.bpp };
        *DISPLAY.lock() = Some((info, pixels.as_ptr() as u64));
    }
    let Some(mut screen) = Console::new(fb, pixels) else { return };
    if replay {
        if let Some(ring) = RING.lock().as_ref() { ring.replay(|bytes| screen.write(bytes)); }
    }
    *SCREEN.lock() = Some(screen);
}

pub(super) fn framebuffer() -> (FramebufferInfo, u64) {
    (*DISPLAY.lock()).unwrap_or_default()
}

pub fn release_to_userspace() {
    if DISPLAY.lock().is_some() { SCREEN.lock().take(); }
}

pub fn update_boot_splash(permille: u16, status: &str, _error: bool) {
    super::boot_progress();
    boot_prof::splash(permille);
    kprintln!("[boot] {}% {}", permille / 10, status);
}

pub fn faulted() -> bool { PANIC.load(Ordering::Acquire) }

pub fn print(args: fmt::Arguments) {
    LOG.print(args);
    try_drain(256);
}

pub fn write_bytes(bytes: &[u8]) {
    LOG.push_chunk(bytes);
    try_drain(256);
}

pub fn try_drain(limit: usize) {
    if faulted() || !lockdep::can_drain_console_now::<Arm64>() { return; }
    LOG.try_drain(4096, |chunk| {
        if let Some(ring) = RING.lock().as_mut() { ring.append(chunk); }
        if let Some(screen) = SCREEN.lock().as_mut() { screen.write(chunk); }
        TX.push_chunk(chunk);
        chunk.len()
    });
    if let Some(port) = UART.try_lock() {
        if port.as_ref().and_then(Pl011::try_read) == Some(b'?') {
            TX.print(format_args!("[rpi5] uptime {} ms clock {} s first frame={} verified={}\n",
                timer::monotonic_ns() / 1_000_000, pal_arm64::wall_clock_secs_kernel(),
                pal_arm64::app_first_frame_seen(), pal_arm64::app_verified()));
        }
        TX.try_drain(limit, |bytes| port.as_ref().map_or(bytes.len(), |uart| uart.transmit(bytes)));
    }
}

struct Fatal;
impl Write for Fatal {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let bytes = text.as_bytes();
        if let Some(mut slot) = RING.try_lock() {
            if let Some(ring) = slot.as_mut() { ring.append(bytes); }
        }
        if let Some(mut slot) = SCREEN.try_lock() {
            if let Some(screen) = slot.as_mut() { screen.write(bytes); }
        }
        if let Some(slot) = UART.try_lock() {
            if let Some(port) = slot.as_ref() { port.write(bytes, timer::monotonic_ns); }
        }
        Ok(())
    }
}

/// Follow only monotonic, aligned frame records on the current stack. Builds
/// without frame pointers can still report the link register and trap frame.
fn backtrace(w: &mut dyn Write) {
    let (sp, mut fp, lr): (u64, u64, u64);
    // SAFETY: sample this core's registers with interrupts masked.
    unsafe { asm!("mov {}, sp", "mov {}, x29", "mov {}, x30", out(reg) sp, out(reg) fp, out(reg) lr, options(nomem, nostack)) };
    let _ = writeln!(w, "kernel LR={lr:#x} SP={sp:#x}");
    let mut floor = sp;
    let limit = sp.saturating_add(entry::BOOT_STACK_SIZE as u64);
    while fp >= floor && fp <= limit.saturating_sub(16) && fp & 15 == 0 && fp >> 48 == 0xffff {
        let par: u64;
        // SAFETY: walk the current EL1 mapping without taking the MMU lock.
        unsafe { asm!("at s1e1r, {}", "isb", "mrs {}, par_el1", in(reg) fp, out(reg) par, options(nostack)) };
        if par & 1 != 0 { break; }
        // SAFETY: the aligned record fits one mapped page on this core's stopped stack.
        let [next, pc] = unsafe { (fp as *const [u64; 2]).read_volatile() };
        if pc.wrapping_sub(entry::kernel_link_base()) >= mmu::kernel_image_len() { break; }
        let _ = writeln!(w, "  {pc:#x}");
        floor = fp + 16;
        fp = next;
    }
}

pub fn fatal(write: impl FnOnce(&mut dyn Write)) -> ! {
    // SAFETY: no scheduling or return after this point.
    unsafe { asm!("msr daifset, #0xf", options(nostack)) };
    if !PANIC.swap(true, Ordering::AcqRel) {
        super::stop_heartbeat();
        let mut out = Fatal;
        write(&mut out);
        backtrace(&mut out);
        let mut sample = [0; 2048];
        let n = sched_arm64::dump_threads_to(&mut sample);
        if let Ok(text) = core::str::from_utf8(&sample[..n]) { let _ = out.write_str(text); }
        super::panic_reset();
    }
    loop { Arm64::halt(); }
}

