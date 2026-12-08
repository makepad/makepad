//! MakepadOS micro-HAL kernel.
//!
//! x86_64: boots from a `BootInfo` (UEFI loader, `makepad-kvm`, or the previous epoch's kexec),
//! brings up every core, checks its own footing, starts the block device, the store and the
//! network responder, starts the resident JIT image when the loader or the store has one, and
//! then serves OTA frames. A `--features selftest` build runs the self-tests instead of the
//! image and ends the run through the hypervisor's exit port.
//!
//! arm64: the Rockchip RK3399 of the Rigol DHO900 (`arch::arm64`): the boot path up to the
//! store and the `KernelPalTable`; it does not start a JIT image yet.

#![no_std]
#![no_main]

extern crate alloc;

/// One whole line on the console (serial, RAM ring, screen), never interleaved with another
/// core's.
#[cfg(target_arch = "x86_64")]
macro_rules! kprintln {
    ($($arg:tt)*) => { $crate::dev::console::print(format_args!("{}\n", format_args!($($arg)*))) };
}
#[cfg(target_arch = "aarch64")]
macro_rules! kprintln {
    ($($arg:tt)*) => { $crate::arch::arm64::uart8250::print(format_args!("{}\n", format_args!($($arg)*))) };
}

mod arch;
#[cfg(target_arch = "x86_64")]
mod dev;
#[cfg(target_arch = "x86_64")]
mod kexec;
#[cfg(target_arch = "x86_64")]
mod mm;
#[cfg(target_arch = "x86_64")]
mod net_safe;
#[cfg(target_arch = "x86_64")]
mod pal;
#[cfg(target_arch = "x86_64")]
mod sched;
#[cfg(all(target_arch = "x86_64", feature = "selftest"))]
mod selftest;
#[cfg(target_arch = "x86_64")]
mod self_update;
#[cfg(target_arch = "x86_64")]
mod store;

#[cfg(target_arch = "x86_64")]
pub use x64::{boot_info, fatal, pstore, record_fatal};

#[cfg(target_arch = "x86_64")]
mod x64 {
    use crate::arch::x86_64::percpu::{self, cpu};
    use crate::arch::x86_64::smp::{self, PREEMPT_TICK_MS};
    use crate::arch::x86_64::{apic, cli, gdt, idt, init_cpu_state, rdmsr, read_cr0, time, CR0_WP, EFER_NXE, MSR_EFER, MSR_PAT};
    use crate::dev::serial::{self, RawWriter};
    use crate::dev::{self, console, gop};
    use crate::mm::heap::KernelHeap;
    use crate::{kexec, mm, net_safe, sched, store};
    use core::fmt::{self, Write};
    use core::panic::PanicInfo;
    use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
    use makepad_os_core::abi::{BootInfo, Pstore, BOOT_FLAG_KEXEC, BOOT_FLAG_KVM, BOOT_FLAG_ROLLED_BACK, BOOT_FLAG_TRIAL_BOOT, VA_BSP_STACK_TOP};
    use makepad_os_core::hal::{HalError, IrqController};
    use makepad_os_core::paging::IA32_PAT_MAKEPADOS;

    #[global_allocator]
    static HEAP: KernelHeap = KernelHeap;

    static BOOT_INFO: AtomicPtr<BootInfo> = AtomicPtr::new(core::ptr::null_mut());
    /// The first fatal path to arrive gets the crash log; later ones only the serial line.
    static PSTORE_TAKEN: AtomicBool = AtomicBool::new(false);

    /// In a self-test build with no kernel pushed, how long the serial line may stay silent
    /// before the run is called done.
    #[cfg(feature = "selftest")]
    const OTA_IDLE_NS: u64 = 500_000_000;

    pub fn boot_info() -> &'static BootInfo {
        unsafe { &*BOOT_INFO.load(Ordering::Acquire) }
    }

    /// The crash log. Writers are the fatal path and, once per boot, the boot line; everyone
    /// else only reads.
    pub fn pstore() -> Option<Pstore<'static>> {
        let bi = BOOT_INFO.load(Ordering::Acquire);
        if bi.is_null() {
            return None;
        }
        let bi = unsafe { &*bi };
        if bi.pstore_phys == 0 || bi.pstore_len == 0 {
            return None;
        }
        Pstore::open(unsafe { core::slice::from_raw_parts_mut(mm::phys_to_virt(bi.pstore_phys), bi.pstore_len as usize) })
    }

    /// Where fatal text goes: the serial line without its lock, the console's RAM ring, the
    /// crash log that survives a kexec and a warm reset and, when the kernel is ending, the
    /// screen.
    pub struct FatalSink {
        log: Option<Pstore<'static>>,
        on_screen: bool,
    }

    impl Write for FatalSink {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let _ = RawWriter.write_str(s);
            console::fatal_write(s, self.on_screen);
            if let Some(log) = &mut self.log {
                log.append(s.as_bytes());
            }
            Ok(())
        }
    }

    fn record(write: impl FnOnce(&mut FatalSink), on_screen: bool) {
        let log = if PSTORE_TAKEN.swap(true, Ordering::AcqRel) { None } else { pstore() };
        let mut sink = FatalSink { log, on_screen };
        write(&mut sink);
        if let Some(log) = &mut sink.log {
            log.end_record();
        }
    }

    /// Writes one crash record. The caller decides what happens to the core afterwards; the
    /// screen stays with whoever draws on it.
    pub fn record_fatal(write: impl FnOnce(&mut FatalSink)) {
        record(write, false)
    }

    /// The end of the line for the whole kernel: take the screen back, record, then leave. A
    /// self-test build ends the run as failed; a production build resets the machine so a
    /// remote box comes back, after holding the panic on a real machine's screen.
    pub fn fatal(write: impl FnOnce(&mut FatalSink)) -> ! {
        cli();
        console::fatal_begin();
        let epoch = unsafe { BOOT_INFO.load(Ordering::Acquire).as_ref() }.map_or(0, |bi| bi.boot_epoch);
        // A fault before this core has its per-CPU block must not read it.
        let core = percpu::core_id_checked();
        let tid = if core.is_some() { percpu::cpu_local().current_tid.load(Ordering::Relaxed) } else { 0 };
        record(
            |w| {
                let _ = match core {
                    Some(core) => write!(w, "[PANIC] epoch={} core={} tid={} ", epoch, core, tid),
                    None => write!(w, "[PANIC] epoch={} core=? (early) ", epoch),
                };
                write(w);
            },
            true,
        );
        #[cfg(feature = "selftest")]
        crate::dev::qemu_exit::exit(false);
        #[cfg(not(feature = "selftest"))]
        {
            console::fatal_hold();
            crate::arch::x86_64::hardware_reboot()
        }
    }

    #[panic_handler]
    fn panic(info: &PanicInfo) -> ! {
        fatal(|w| {
            let _ = writeln!(w, "{}", info);
        })
    }

    /// Entry from the loader: `rdi` = `BootInfo` (direct-map address), on the boot stack,
    /// interrupts off, paging/NX/WP/PAT already as the kernel wants them.
    ///
    /// # Safety
    /// Only a loader that built the address space described in `makepad_os_core::abi` may jump here.
    #[unsafe(no_mangle)]
    #[unsafe(link_section = ".text._start")]
    pub unsafe extern "C" fn _start(boot_info: *const BootInfo) -> ! {
        kernel_main(boot_info)
    }

    fn kernel_main(bi_ptr: *const BootInfo) -> ! {
        serial::init();
        time::mark_boot();
        let bi = unsafe { &*bi_ptr };
        if let Err(why) = bi.validate() {
            fatal(|w| {
                let _ = writeln!(w, "BootInfo rejected: {}", why);
            });
        }
        BOOT_INFO.store(bi_ptr as *mut BootInfo, Ordering::Release);

        init_cpu_state();
        unsafe {
            gdt::init(0, VA_BSP_STACK_TOP, gdt::bsp_fault_stack_top(), gdt::bsp_nmi_stack_top());
            idt::build();
        }
        idt::load();
        percpu::install(0, 0);
        kprintln!(
            "MakepadOS: epoch {} slot {} via {}{}{}{}",
            bi.boot_epoch,
            bi.boot_slot,
            if bi.boot_flags & BOOT_FLAG_KVM != 0 { "makepad-kvm" } else { "UEFI" },
            if bi.boot_flags & BOOT_FLAG_KEXEC != 0 { " + kexec" } else { "" },
            if bi.boot_flags & BOOT_FLAG_TRIAL_BOOT != 0 { ", trial boot" } else { "" },
            if bi.boot_flags & BOOT_FLAG_ROLLED_BACK != 0 { ", rolled back" } else { "" }
        );

        mm::init(bi);
        mm::vmm::init(bi);
        if serial::init_fch_mmio() {
            kprintln!("[serial] AMD FCH MMIO DesignWare 8250 UART active");
        }
        mm::heap::init();
        apic::init_legacy_pic();
        if let Err(e) = unsafe { apic::PlatformIrqController.init() } {
            fatal(|w| {
                let _ = writeln!(w, "interrupt controller: {:?}", e);
            });
        }
        let bsp = cpu(0);
        bsp.apic_id.store(apic::local_apic_id(), Ordering::Relaxed);
        bsp.kernel_stack_top.store(VA_BSP_STACK_TOP, Ordering::Relaxed);
        bsp.fault_stack_top.store(gdt::bsp_fault_stack_top(), Ordering::Relaxed);
        bsp.nmi_stack_top.store(gdt::bsp_nmi_stack_top(), Ordering::Relaxed);
        bsp.online.store(true, Ordering::Release);
        time::calibrate(bi);
        kprintln!(
            "[time] tsc {} kHz by {}{}, lapic timer {} ticks/ms, {}",
            time::tsc_khz(),
            time::tsc_source(),
            if time::tsc_invariant() { "" } else { " (not invariant)" },
            time::lapic_ticks_per_ms(),
            if apic::is_x2apic() { "x2APIC" } else { "xAPIC" }
        );
        gop::init(bi);
        console::attach_framebuffer();
        if let Some(mut log) = pstore() {
            if log.records() != 0 {
                kprintln!("[pstore] {} crash record(s) kept from earlier boots", log.records());
            }
            // One line per boot, so a crash record can be placed between the boots around it.
            let mut line = BootLine { buf: [0; 64], len: 0 };
            let _ = writeln!(line, "[BOOT] epoch={} slot={} flags={:#x}", bi.boot_epoch, bi.boot_slot, bi.boot_flags);
            log.append(&line.buf[..line.len]);
        }

        sched::init_bsp();
        smp::bring_up(bi);
        apic::timer_start_periodic(PREEMPT_TICK_MS);
        // Everything after bring-up runs as a thread pinned to the boot core, the one core a
        // kexec can be done from; this boot context becomes that core's idle thread.
        match sched::spawn(post_boot, 0, Some(0)) {
            Some(main) => kprintln!("[sched] main thread {} on core 0", main.tid()),
            None => fatal(|w| {
                let _ = writeln!(w, "no memory for the main thread");
            }),
        }
        sched::idle_loop()
    }

    struct BootLine {
        buf: [u8; 64],
        len: usize,
    }

    impl Write for BootLine {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let n = s.len().min(self.buf.len() - self.len);
            self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            Ok(())
        }
    }

    /// What every boot checks about its own footing before it starts anything: a handful of
    /// register reads, far under a millisecond.
    fn boot_sanity(bi: &BootInfo) -> Result<(), &'static str> {
        bi.validate()?;
        if read_cr0() & CR0_WP == 0 {
            return Err("CR0.WP is clear: read-only pages would be writable by the kernel");
        }
        if rdmsr(MSR_EFER) & EFER_NXE == 0 {
            return Err("EFER.NXE is clear: no page can be made non-executable");
        }
        if rdmsr(MSR_PAT) != IA32_PAT_MAKEPADOS {
            return Err("IA32_PAT is not the table the page flags assume");
        }
        Ok(())
    }

    fn post_boot(_: usize) {
        let bi = boot_info();
        if let Err(why) = boot_sanity(bi) {
            fatal(|w| {
                let _ = writeln!(w, "boot sanity check: {}", why);
            });
        }
        let uart = serial::uart();
        if !uart.present() {
            kprintln!("[serial] no UART at COM1: this console is on the screen and in the RAM ring only");
        } else if uart.dropped() != 0 {
            kprintln!("[serial] {} bytes not sent: the transmitter stopped draining", uart.dropped());
        }
        dev::init(bi);
        if bi.net.present != 0 {
            kprintln!(
                "[boot] net cfg: ip={}.{}.{}.{}/{} gw={}.{}.{}.{} watchdog_secs={}",
                bi.net.ip[0], bi.net.ip[1], bi.net.ip[2], bi.net.ip[3], bi.net.prefix,
                bi.net.gateway[0], bi.net.gateway[1], bi.net.gateway[2], bi.net.gateway[3],
                bi.net.watchdog_secs()
            );
        }
        if bi.net.watchdog_secs() != 0 {
            crate::arch::x86_64::watchdog::system_arm(bi.net.watchdog_secs());
        }
        match store::mount() {
            Ok(()) => {
                let _ = store::with(|s| {
                    kprintln!(
                        "[store] {}: generation {}, {} keys, {} extents, {} blocks free",
                        store::backend_name(),
                        s.superblock().generation,
                        s.kv_count(),
                        s.extent_count(),
                        s.free_blocks()
                    );
                    Ok(())
                });
            }
            Err(HalError::NotFound) if dev::virtio_blk::is_up() => kprintln!("[store] the disk holds no store"),
            Err(HalError::NotFound) => {}
            Err(e) => kprintln!("[store] not mounted: {:?}", e),
        }
        // Before anything that could hang: is this the trial boot of a staged kernel?
        crate::self_update::on_boot(bi);
        if let Some(tid) = net_safe::start() {
            kprintln!("[net-safe] thread {} answers on UDP port {}", tid, makepad_os_core::abi::NET_SAFE_UDP_PORT);
            if bi.net.present != 0 {
                let ip = net_safe::local_ip();
                kprintln!("[net-safe] address {}.{}.{}.{}/{} from the boot volume", ip[0], ip[1], ip[2], ip[3], bi.net.prefix);
            }
        }
        kprintln!("[boot] epoch {} up {} ms after entry", bi.boot_epoch, time::monotonic_ns() / 1_000_000);
        #[cfg(feature = "selftest")]
        {
            let passed = crate::selftest::run(bi);
            kprintln!(
                "[boot] epoch {} self-tests {} {} ms after entry, {} context switches",
                bi.boot_epoch,
                if passed { "passed" } else { "FAILED" },
                time::monotonic_ns() / 1_000_000,
                sched::context_switches()
            );
            if !passed {
                crate::dev::qemu_exit::exit(false);
            }
            if bi.boot_flags & BOOT_FLAG_KEXEC == 0 {
                // A kernel pushed now replaces this one and the run continues in the next epoch.
                kexec::serve_ota(Some(OTA_IDLE_NS));
            }
            crate::selftest::print_verdict(bi);
            // A self-test kernel the loader also handed an image runs it after its tests; the
            // image ends the run through `kernel_exit`.
            if bi.initrd_len != 0 && crate::pal::start_jit_host(bi).is_some() {
                loop {
                    kexec::serve_ota(None);
                }
            }
            crate::dev::qemu_exit::exit(true)
        }
        #[cfg(not(feature = "selftest"))]
        {
            // The image runs on its own threads; this one stays the kernel's line to the
            // outside (and the only one a kexec is done from).
            crate::pal::start_jit_host(bi);
            loop {
                kexec::serve_ota(None);
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[global_allocator]
static KERNEL_HEAP: arch::arm64::mm_heap::KernelHeap = arch::arm64::mm_heap::KernelHeap;

#[cfg(target_arch = "aarch64")]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    if arch::arm64::apple_boot::is_active() {
        arch::arm64::apple_boot::fatal_panic(info);
    }
    arch::arm64::uart8250::fatal(|w| {
        use makepad_os_core::hal::Arch;
        let _ = writeln!(w, "[PANIC] core {}: {}", arch::CurrentArch::local_core_id(), info);
    })
}
