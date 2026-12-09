//! The kernel's side of the resident JIT image: loading `makepad-jit`, and the
//! `KernelPalTable` its C library layer calls.
//!
//! The image is a static Linux x86-64 executable linked at 1 GiB. It runs in ring 0 in the
//! kernel's own address space; a call through the table is a plain function call. Its threads
//! differ from kernel threads in what they run on (`sched::spawn_jit`): large demand-paged
//! stacks. That is why every entry below that can reach the frame allocator, the reservation
//! table or the heap first touches the stack it is about to use (`probe_stack`): those locks
//! are also taken to bring a stack page in, so a page that is missing must come in before
//! they are held, never under them.

use crate::arch::x86_64::percpu::{self, cpu};
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::uaccess;
use crate::arch::x86_64::{cpuid, halt_forever, hardware_reboot, idt, outb, rdtsc, vmm as hv_vmm, RacyCell};
use crate::dev::{console, input, net, pci, xhci::UsbPlatform};
use makepad_os_core::abi::{
    UsbAudioDeviceInfo, UsbAudioStreamCfg, UsbBlkDeviceInfo, UsbDeviceSummary, UsbMidiEvent, UsbMidiPortInfo,
    UsbSerialConfig, UsbSerialPortInfo, UsbVideoDeviceInfo, UsbVideoFrameMeta, UsbVideoStreamCfg, UsbXferReq,
};
use makepad_os_usb_class::raw as usb_raw;
use crate::mm::{self, phys_to_virt, vmm, PAGE_SIZE};
use crate::sched::futex::{self, FutexWaitResult};
use crate::sched::{self, TidError};
use crate::{net_safe, store};
use alloc::vec::Vec;
use core::alloc::Layout;
use core::arch::asm;
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::{
    BootInfo, CpuTopoEntry, FramebufferInfo, IrqInject, KernelPalTable, StoreKvSnap, PalFaultHandler, PciDeviceDesc, RtThreadConfig, VcpuRunState, VirtioInputEvent, BOOT_FLAG_KVM,
    JIT_STACK_MAX, KERNEL_PAL_MAGIC, KERNEL_PAL_VERSION, PAL_MAP_DECOMMIT, PAL_MAP_FIXED, PAL_MAP_FIXED_NOREPLACE, PAL_PROT_EXEC, PAL_PROT_READ, PAL_PROT_WRITE,
    VA_JIT_HOST_BASE, VA_JIT_HOST_END, VA_WC_BASE, WALL_CLOCK_FALLBACK_SECS, WX_ALIAS_DELTA,
};
use makepad_os_core::elf::{ElfTlsInfo, ParsedElf64, EM_X86_64};
use makepad_os_core::hal::{CodeProt, CoreRole, HalError, PageFlags};
use makepad_os_core::lz4_boot;
use makepad_os_core::{abi::WallClockInfo, wall_clock::*};
use crate::arch::x86_64::{acpi_reader, rtc, KLock};
use makepad_os_core::net_proto::{Endpoint, ETH_MAX_FRAME};
use makepad_os_core::ota::{OtaPatchMeta, OtaStatus};
use makepad_os_core::rt::RtError;
use makepad_os_core::store::{BlockDevice, STORE_BLOCK_SIZE, STORE_MAX_KEY_LEN};
use makepad_os_core::crc32::Crc32;

/// Linux's error numbers, which is what the image's C library layer speaks.
const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const ESRCH: i32 = 3;
const EINTR: i32 = 4;
const EIO: i32 = 5;
const EBADF: i32 = 9;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EACCES: i32 = 13;
const EFAULT: i32 = 14;
const _: () = assert!(uaccess::EFAULT == -EFAULT);
const EEXIST: i32 = 17;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const ENOSYS: i32 = 38;
const ETIMEDOUT: i32 = 110;

/// The store key a resident JIT image is loaded from when the loader passed none.
const IMAGE_KEY: &[u8] = b"/sys/makepad-jit.elf";
/// Preferred LZ4-compressed store key for the resident JIT image.
const IMAGE_LZ4_KEY: &[u8] = b"/sys/makepad-jit.elf.lz4";
/// Upper bound on an uncompressed resident JIT image decoded from `MKPLZ401`.
const MAX_JIT_IMAGE_BYTES: u64 = 256 << 20;
/// What the hypervisor's exit port takes (`makepad-kvm` ends its run on it).
const EXIT_PORT: u16 = 0xF4;
const EXIT_PASS: u8 = 0x10;
const EXIT_FAIL: u8 = 0x11;
/// How far below its stack pointer an entry makes sure the stack is there: more than any
/// kernel path uses (kernel threads live on 64 KiB).
const PROBE_BYTES: u64 = 48 << 10;
const ELF_PHDR_LEN: usize = 56;

fn errno(e: HalError) -> i32 {
    match e {
        HalError::Unsupported => ENOSYS,
        HalError::InvalidArg | HalError::UnalignedAddress | HalError::WxViolation => EINVAL,
        HalError::OutOfMemory => ENOMEM,
        HalError::AlreadyMapped => EEXIST,
        HalError::NotMapped | HalError::NotFound => ENOENT,
        HalError::Io | HalError::Corrupt => EIO,
        HalError::NoSpace => ENOSPC,
    }
}

fn status(result: Result<(), HalError>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => -errno(e),
    }
}

/// Reads one byte of every page in the `PROBE_BYTES` below the caller's frame, so each is
/// there before a lock is taken that bringing it in would need. Cost: 12 loads.
#[inline(always)]
fn probe_stack() {
    let anchor = 0u8;
    let sp = &raw const anchor as u64;
    let mut below = PAGE_SIZE;
    while below <= PROBE_BYTES {
        unsafe { ((sp - below) as *const u8).read_volatile() };
        below += PAGE_SIZE;
    }
}

unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        &[]
    } else {
        core::slice::from_raw_parts(ptr, len)
    }
}

unsafe fn bytes_mut<'a>(ptr: *mut u8, len: usize) -> &'a mut [u8] {
    if len == 0 {
        &mut []
    } else {
        core::slice::from_raw_parts_mut(ptr, len)
    }
}

// ---------------------------------------------------------------------------------------------
// Virtual memory and code units
// ---------------------------------------------------------------------------------------------

extern "C" fn wx_reserve_unit(at_hint: u64, code_len: usize, rest_len: usize, out_rw_alias: *mut u64) -> u64 {
    probe_stack();
    match vmm::wx_reserve_unit(at_hint, code_len as u64, rest_len as u64) {
        Ok(base) => {
            if !out_rw_alias.is_null() {
                unsafe { out_rw_alias.write(base + WX_ALIAS_DELTA) };
            }
            base
        }
        Err(_) => 0,
    }
}

/// The whole pages that `[addr, addr + len)` touches.
fn page_span(addr: u64, len: usize) -> Option<(u64, u64)> {
    let base = addr & !(PAGE_SIZE - 1);
    let end = addr.checked_add(len as u64)?.checked_next_multiple_of(PAGE_SIZE)?;
    (end > base).then_some((base, end - base))
}

extern "C" fn wx_protect_rx(rx_addr: u64, len: usize, prot: u8) -> i32 {
    probe_stack();
    let prot = match prot {
        0 => CodeProt::None,
        1 => CodeProt::ReadOnly,
        2 => CodeProt::ReadExec,
        _ => return -EINVAL,
    };
    match page_span(rx_addr, len) {
        Some((base, len)) => status(vmm::vma_protect_wx(base, len, prot)),
        None => -EINVAL,
    }
}

extern "C" fn wx_retire_unit(rx_base: u64, code_len: usize, rest_len: usize) {
    probe_stack();
    let _ = vmm::wx_retire_unit(rx_base, code_len as u64, rest_len as u64);
}

/// x86-64 keeps its instruction cache coherent with writes through either view, and code is
/// published to other threads only after it is written: nothing to do.
extern "C" fn icache_sync(_rx_addr: u64, _len: usize) {}

fn anon_flags(prot: u32) -> PageFlags {
    let mut flags = PageFlags(0);
    if prot & (PAL_PROT_READ | PAL_PROT_WRITE | PAL_PROT_EXEC) != 0 {
        flags = flags.union(PageFlags::READ); // x86-64 has no page that is writable or executable but unreadable
    }
    if prot & PAL_PROT_WRITE != 0 {
        flags = flags.union(PageFlags::WRITE);
    }
    if prot & PAL_PROT_EXEC != 0 {
        flags = flags.union(PageFlags::EXEC);
    }
    flags
}

extern "C" fn vm_map_copy(hint: u64, len: usize, prot: u32, flags: u32, src: *const u8, src_len: usize) -> u64 {
    probe_stack();
    if !makepad_os_core::abi::valid_map_copy(len, prot, flags, src, src_len)
        || (src_len != 0 && !uaccess::user_range_ok(src as usize, src_len)) { return 0; }
    let Some(span) = (len as u64).checked_next_multiple_of(PAGE_SIZE) else { return 0 };
    let Ok(mut frames) = makepad_os_core::paging::copy_tables::Frames::populate((span / PAGE_SIZE) as usize,
        || mm::alloc_zeroed_frame().map(|p| p.0), |pa| { let _ = mm::free_order(makepad_os_core::hal::PhysAddr(pa), 0); },
        |i, pa| {
            let off = i * PAGE_SIZE as usize;
            let n = (PAGE_SIZE as usize).min(src_len.saturating_sub(off));
            if n != 0 {
                let buf = unsafe { core::slice::from_raw_parts_mut(phys_to_virt(pa), n) };
                unsafe { uaccess::try_copy_from_user(buf, src as usize + off) }.map_err(|_| HalError::InvalidArg)?;
            }
            Ok(())
        }) else { return 0 };
    let hint = if flags == 0 { hint & !(PAGE_SIZE - 1) } else { hint };
    vmm::vma_map_copy(hint, span, anon_flags(prot), flags != 0, flags == PAL_MAP_FIXED_NOREPLACE, &mut frames).unwrap_or(0)
}

extern "C" fn vm_map_anon(hint: u64, len: usize, prot: u32, flags: u32) -> u64 {
    probe_stack();
    let Some(len) = (len as u64).checked_next_multiple_of(PAGE_SIZE).filter(|&len| len != 0) else { return 0 };
    if flags & PAL_MAP_DECOMMIT != 0 {
        return match vmm::vma_decommit_range(hint, len) {
            Ok(_) => hint,
            Err(_) => 0,
        };
    }
    let noreplace = flags & PAL_MAP_FIXED_NOREPLACE != 0;
    vmm::vma_reserve_anon(hint & !(PAGE_SIZE - 1), len, anon_flags(prot), noreplace || flags & PAL_MAP_FIXED != 0, noreplace).unwrap_or(0)
}

extern "C" fn vm_unmap(addr: u64, len: usize) -> i32 {
    probe_stack();
    match page_span(addr, len) {
        Some((base, len)) if base == addr => status(vmm::vma_unmap(base, len)),
        _ => -EINVAL,
    }
}

extern "C" fn vm_protect(addr: u64, len: usize, prot: u32) -> i32 {
    probe_stack();
    let Some((base, len)) = page_span(addr, len).filter(|&(base, _)| base == addr) else { return -EINVAL };
    // Code keeps its write alias: only its read+execute view changes, and never to writable.
    if vmm::vma_lookup(base).is_some_and(|vma| matches!(vma.kind, vmm::VmaKind::JitCode { .. })) {
        let code = match prot {
            0 => CodeProt::None,
            p if p & PAL_PROT_WRITE != 0 => return -EACCES,
            p if p & PAL_PROT_EXEC != 0 => CodeProt::ReadExec,
            _ => CodeProt::ReadOnly,
        };
        return status(vmm::vma_protect_wx(base, len, code));
    }
    status(vmm::vma_protect(base, len, anon_flags(prot)))
}

extern "C" fn vm_reserve_arena_4g() -> u64 {
    probe_stack();
    vmm::vma_reserve_arena_4g().unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// The kernel heap
// ---------------------------------------------------------------------------------------------

extern "C" fn heap_alloc(size: usize, align: usize) -> *mut u8 {
    probe_stack();
    match Layout::from_size_align(size.max(1), align.max(1)) {
        Ok(layout) => unsafe { alloc::alloc::alloc(layout) },
        Err(_) => core::ptr::null_mut(),
    }
}

extern "C" fn heap_dealloc(ptr: *mut u8, size: usize, align: usize) {
    probe_stack();
    if let (false, Ok(layout)) = (ptr.is_null(), Layout::from_size_align(size.max(1), align.max(1))) {
        unsafe { alloc::alloc::dealloc(ptr, layout) };
    }
}

extern "C" fn heap_realloc(ptr: *mut u8, old_size: usize, align: usize, new_size: usize) -> *mut u8 {
    probe_stack();
    if ptr.is_null() {
        return heap_alloc(new_size, align);
    }
    match Layout::from_size_align(old_size.max(1), align.max(1)) {
        Ok(layout) => unsafe { alloc::alloc::realloc(ptr, layout, new_size.max(1)) },
        Err(_) => core::ptr::null_mut(),
    }
}

// ---------------------------------------------------------------------------------------------
// Threads, futex, clocks, entropy, samples
// ---------------------------------------------------------------------------------------------

/// The image's thread-local template, set once before its first thread starts.
static IMAGE_TLS: RacyCell<ElfTlsInfo> = RacyCell::new(ElfTlsInfo::NONE);

extern "C" fn thread_spawn(entry: extern "C" fn(*mut u8), arg: *mut u8, stack_size: usize, detached: u32) -> u64 {
    probe_stack();
    let tls = unsafe { &*IMAGE_TLS.get() };
    sched::spawn_jit(entry, arg, stack_size, tls, random_u64(), detached != 0).unwrap_or(0)
}

fn tid_status(result: Result<(), TidError>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(TidError::NoSuchThread) => -ESRCH,
        Err(TidError::NotJoinable) => -EINVAL,
    }
}

extern "C" fn thread_join(tid: u64) -> i32 {
    probe_stack();
    tid_status(sched::join_by_tid(tid))
}

extern "C" fn thread_detach(tid: u64) -> i32 {
    probe_stack();
    tid_status(sched::detach_by_tid(tid))
}

extern "C" fn thread_current() -> u64 {
    sched::current_tid()
}

extern "C" fn thread_yield() {
    sched::yield_now();
}

extern "C" fn thread_set_name(ptr: *const u8, len: usize) {
    probe_stack();
    sched::set_current_name(unsafe { bytes(ptr, len) });
}

extern "C" fn thread_get_name(tid: u64, out: *mut u8, cap: usize) -> usize {
    probe_stack();
    let name = sched::with_jit_thread(tid, |jit| *jit.name.lock());
    match name {
        Some((name, len)) => {
            let n = len.min(cap);
            unsafe { bytes_mut(out, n) }.copy_from_slice(&name[..n]);
            n
        }
        None => 0,
    }
}

extern "C" fn thread_kick(tid: u64) -> i32 {
    probe_stack();
    tid_status(sched::kick_by_tid(tid))
}

extern "C" fn thread_is_rt() -> u32 {
    u32::from(cpu(sched::current_core()).role() == CoreRole::HardRt)
}

/// Takes the calling thread's pending kick. A kick that finds its thread on its way into or
/// out of a sleep ends that sleep with `-EINTR`: the image's library then runs what the kick
/// was for.
fn kicked() -> bool {
    let saved = crate::arch::x86_64::rflags();
    crate::arch::x86_64::cli();
    let taken = sched::take_kick();
    if saved & (1 << 9) != 0 {
        crate::arch::x86_64::sti();
    }
    taken
}

extern "C" fn futex_wait(addr: *const u32, expected: u32, timeout_ns: i64) -> i32 {
    probe_stack();
    if addr.is_null() || addr as usize % 4 != 0 {
        return -EINVAL;
    }
    sleep_on_user(addr as usize, expected, u64::try_from(timeout_ns).ok())
}

fn sleep_on_user(addr: usize, expected: u32, timeout_ns: Option<u64>) -> i32 {
    if !uaccess::user_range_ok(addr, 4) {
        return -EFAULT;
    }
    sched::with_current_jit(|jit| jit.wait_addr.store(addr as u64, Ordering::Release));
    let result = if kicked() { None } else { Some(futex::futex_wait_user(addr, expected, timeout_ns)) };
    sched::with_current_jit(|jit| jit.wait_addr.store(0, Ordering::Release));
    match result {
        None => -EINTR,
        Some(Err(e)) => e,
        Some(Ok(FutexWaitResult::Mismatch)) => -EAGAIN,
        Some(Ok(FutexWaitResult::TimedOut)) => -ETIMEDOUT,
        Some(Ok(FutexWaitResult::Woken)) if kicked() => -EINTR,
        Some(Ok(FutexWaitResult::Woken)) => 0,
    }
}

/// The sleep of every entry that waits: on `word` while it holds `expected`, for at most
/// `timeout_ns`, and so that a kick ends it. 0 when woken, else `-EAGAIN` (the word had moved
/// on), `-ETIMEDOUT` or `-EINTR` (kicked).
fn sleep_on(word: &AtomicU32, expected: u32, timeout_ns: Option<u64>) -> i32 {
    // From here a kick finds this thread through the word it sleeps on.
    sched::with_current_jit(|jit| jit.wait_addr.store(word as *const AtomicU32 as u64, Ordering::Release));
    let result = if kicked() { None } else { Some(futex::futex_wait(word, expected, timeout_ns)) };
    sched::with_current_jit(|jit| jit.wait_addr.store(0, Ordering::Release));
    match result {
        None => -EINTR,
        Some(FutexWaitResult::Mismatch) => -EAGAIN,
        Some(FutexWaitResult::TimedOut) => -ETIMEDOUT,
        Some(FutexWaitResult::Woken) if kicked() => -EINTR,
        Some(FutexWaitResult::Woken) => 0,
    }
}

/// What is left of a wait that began with `timeout_ns` (negative: no limit) and ends at
/// `deadline`: `Err` when the time is up.
fn remaining(deadline: Option<u64>) -> Result<Option<u64>, ()> {
    match deadline {
        None => Ok(None),
        Some(deadline) => match deadline.checked_sub(monotonic_ns()) {
            Some(left) if left > 0 => Ok(Some(left)),
            _ => Err(()),
        },
    }
}

extern "C" fn futex_wake(addr: *const u32, count: u32) -> u32 {
    probe_stack();
    if addr as usize % 4 != 0 || !uaccess::user_range_ok(addr as usize, 4) {
        return 0;
    }
    futex::futex_wake_addr(addr as usize, count)
}

extern "C" fn thread_set_sched(class: u32, core_pref: u32) -> i32 {
    use makepad_os_core::abi::{CORE_PREF_LITTLE_ONLY, SCHED_CLASS_IDLE};
    if class > SCHED_CLASS_IDLE || core_pref > CORE_PREF_LITTLE_ONLY { -EINVAL } else { 0 }
}

extern "C" fn thread_current_cpu() -> u32 { sched::current_core() }
extern "C" fn reboot_mode(mode: u32) -> i32 {
    if mode > makepad_os_core::abi::REBOOT_SAFE_MODE { -EINVAL } else { -ENOSYS }
}

extern "C" fn boot_notify(event: u32) -> i32 {
    use makepad_os_core::abi::{BOOT_NOTIFY_APP_FIRST_FRAME, BOOT_NOTIFY_APP_EXITED, BOOT_NOTIFY_APP_FAILED, BOOT_NOTIFY_APP_VERIFIED};
    match event {
        BOOT_NOTIFY_APP_FIRST_FRAME | BOOT_NOTIFY_APP_EXITED | BOOT_NOTIFY_APP_FAILED | BOOT_NOTIFY_APP_VERIFIED => 0,
        _ => -EINVAL,
    }
}

extern "C" fn thread_cpu_ns() -> u64 { pal_monotonic_ns() }

extern "C" fn pal_monotonic_ns() -> u64 {
    monotonic_ns()
}

static RANDOM_STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

pub(crate) fn mix_tpm_entropy(seed: &[u8; 32]) {
    let mut digest = makepad_os_core::ota::Sha256::digest(seed);
    RANDOM_STATE.fetch_xor(u64::from_le_bytes(digest[..8].try_into().unwrap()), Ordering::Relaxed);
    makepad_os_core::aead::wipe_bytes(&mut digest);
}

/// 64 random bits: the CPU's generator when it has one (RDRAND, an integer instruction), else
/// the timestamp counter stirred through SplitMix64. The second is no cryptographic source;
/// it seeds hash tables and stack canaries, which is all this slice asks of it.
fn random_u64() -> u64 {
    if cpuid(1, 0).2 & (1 << 30) != 0 {
        for _ in 0..16 {
            let (value, ok): (u64, u8);
            unsafe { asm!("rdrand {v}", "setc {ok}", v = out(reg) value, ok = out(reg_byte) ok, options(nomem, nostack)) };
            if ok != 0 {
                return value;
            }
        }
    }
    let mut z = RANDOM_STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed) ^ rdtsc().rotate_left(17) ^ monotonic_ns();
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

extern "C" fn getrandom(dst: *mut u8, len: usize) -> usize {
    for chunk in unsafe { bytes_mut(dst, len) }.chunks_mut(8) {
        chunk.copy_from_slice(&random_u64().to_le_bytes()[..chunk.len()]);
    }
    len
}

extern "C" fn sample_drain(tid: u64, out_pc_fp: *mut [u64; 2], cap: usize) -> usize {
    probe_stack();
    let mut samples = [[0u64; 2]; sched::thread::SAMPLE_RING];
    let want = cap.min(samples.len());
    let n = sched::with_jit_thread(tid, |jit| jit.samples.drain(&mut samples[..want])).unwrap_or(0);
    if n != 0 {
        unsafe { core::slice::from_raw_parts_mut(out_pc_fp, n) }.copy_from_slice(&samples[..n]);
    }
    n
}

// ---------------------------------------------------------------------------------------------
// Faults, console, exit
// ---------------------------------------------------------------------------------------------

extern "C" fn install_fault_hook(cb: PalFaultHandler) {
    idt::set_image_fault_hook(cb);
}

/// Text for the kernel console (serial line, RAM ring and, while the kernel still has it, the
/// screen), as it comes and whatever its length. Bytes that are no UTF-8 are shown as `?`.
extern "C" fn console_write(ptr: *const u8, len: usize) {
    probe_stack();
    let mut rest = unsafe { bytes(ptr, len) };
    while !rest.is_empty() {
        match core::str::from_utf8(rest) {
            Ok(text) => {
                console::print(format_args!("{}", text));
                break;
            }
            Err(e) => {
                let (good, bad) = rest.split_at(e.valid_up_to());
                console::print(format_args!("{}?", core::str::from_utf8(good).unwrap_or("")));
                rest = &bad[e.error_len().unwrap_or(bad.len()).max(1).min(bad.len())..];
            }
        }
    }
}

/// The image is done. Under a hypervisor (the `makepad-kvm` monitor, or QEMU with its
/// `isa-debug-exit` device at the exit port) the run ends with its verdict there; bare metal
/// never touches that port. A run the port did not end (bare metal, or a hypervisor without
/// the device) records the exit and restarts the machine.
extern "C" fn kernel_exit(code: i32) -> ! {
    let bi = crate::boot_info();
    let kvm = bi.boot_flags & BOOT_FLAG_KVM != 0;
    // CPUID.1:ECX[31] is set by every hypervisor and clear on real hardware.
    if kvm || cpuid(1, 0).2 & (1 << 31) != 0 {
        kprintln!("[jit] the JIT image exited with {}", code);
        crate::dev::console::flush_serial_bounded(50_000_000);
        outb(EXIT_PORT, if code == 0 { EXIT_PASS } else { EXIT_FAIL });
        if kvm {
            halt_forever()
        }
    }
    crate::record_fatal(|w| {
        let _ = writeln!(w, "[EXIT] epoch={} the JIT image exited with {}", bi.boot_epoch, code);
    });
    hardware_reboot()
}

// ---------------------------------------------------------------------------------------------
// makepad-store
// ---------------------------------------------------------------------------------------------

extern "C" fn store_seq() -> u64 { store::store_seq() }
extern "C" fn store_source_seq() -> u64 { store::store_source_seq() }

extern "C" fn store_get(key: *const u8, key_len: usize, out: *mut u8, cap: usize) -> i64 {
    probe_stack();
    let key = unsafe { bytes(key, key_len) };
    let result = store::with(|s| {
        let len = s.stat_kv(key)?.ok_or(HalError::NotFound)?.byte_len as usize;
        if len <= cap {
            s.get_kv(key, unsafe { bytes_mut(out, cap) })?;
        }
        Ok(len)
    });
    result.map_or_else(|e| -i64::from(errno(e)), |len| len as i64)
}

extern "C" fn store_kv_stat(key: *const u8, key_len: usize, len: *mut u64, ident: *mut u64) -> i32 {
    probe_stack();
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -ENOENT; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut name[..key_len], key as usize) } { return e; }
    let (n, id) = match store::kv_stat(&name[..key_len]) { Ok(meta) => meta, Err(e) => return -errno(e) };
    for (out, value) in [(len, n), (ident, id)] {
        if !out.is_null() {
            if let Err(e) = unsafe { uaccess::try_copy_to_user(out as usize, &value.to_ne_bytes()) } { return e; }
        }
    }
    0
}

extern "C" fn store_kv_open(key: *const u8, key_len: usize, out: *mut StoreKvSnap) -> i32 {
    probe_stack();
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -ENOENT; }
    if !uaccess::user_range_ok(out as usize, size_of::<StoreKvSnap>()) { return -EFAULT; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let name = &mut name[..key_len];
    if let Err(e) = unsafe { uaccess::try_copy_from_user(name, key as usize) } { return e; }
    let result = store::with(|s| {
        let snap = s.snapshot_kv(name)?;
        let handle = store::pins().lock().open(snap, store::mount_seq(), name).ok_or(HalError::OutOfMemory)?;
        Ok(StoreKvSnap { handle, byte_len: u64::from(snap.byte_len), ident: snap.ident() })
    });
    let meta = match result { Ok(meta) => meta, Err(e) => return -errno(e) };
    // repr(C), three initialized u64s, and no padding.
    let bytes = unsafe { core::slice::from_raw_parts((&raw const meta).cast(), size_of::<StoreKvSnap>()) };
    if let Err(e) = unsafe { uaccess::try_copy_to_user(out as usize, bytes) } {
        store::pins().lock().close(meta.handle);
        return e;
    }
    0
}

extern "C" fn store_read_kv_range(handle: u64, off: u64, out: *mut u8, len: usize) -> i64 {
    probe_stack();
    // Keep an extra reference until the copy finishes, even if another thread closes the handle.
    let Some((snap, mount)) = store::pins().lock().inc_reader(handle) else { return -i64::from(EBADF) };
    let read = || -> Result<usize, i32> {
        if store::mount_seq() != mount { return Err(EIO); }
        let count = len.min(u64::from(snap.byte_len).saturating_sub(off) as usize);
        if count == 0 { return Ok(0); }
        if !uaccess::user_range_ok(out as usize, count) { return Err(EFAULT); }
        let mut bounce = [0; STORE_BLOCK_SIZE];
        let whole = off == 0 && count == snap.byte_len as usize;
        let mut crc = Crc32::new();
        let mut copied = 0;
        while copied < count {
            let n = bounce.len().min(count - copied);
            store::with(|s| {
                if store::mount_seq() != mount { return Err(HalError::Io); }
                s.read_snapshot(&snap, off + copied as u64, &mut bounce[..n])
            }).map_err(errno)?;
            if whole { crc.update(&bounce[..n]); }
            unsafe { uaccess::try_copy_to_user(out as usize + copied, &bounce[..n]) }.map_err(|e| -e)?;
            copied += n;
        }
        if whole && crc.finish() != snap.payload_crc32 { return Err(EIO); }
        Ok(copied)
    };
    let result = read();
    store::pins().lock().dec_reader(handle);
    result.map_or_else(|e| -i64::from(e), |n| n as i64)
}

extern "C" fn store_kv_close(handle: u64) -> i32 {
    probe_stack();
    if store::pins().lock().close(handle) { 0 } else { -EBADF }
}

extern "C" fn vm_map_store_kv(_: u64, _: u64, _: usize, _: u32, _: u32, _: u64) -> u64 { 0 }

extern "C" fn store_put(key: *const u8, key_len: usize, data: *const u8, data_len: usize) -> i32 {
    probe_stack();
    status(store::with(|s| s.put_kv(unsafe { bytes(key, key_len) }, unsafe { bytes(data, data_len) })))
}

extern "C" fn store_put_ident(key: *const u8, key_len: usize, data: *const u8, data_len: usize, out: *mut u64) -> i32 {
    probe_stack();
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN || data_len > u32::MAX as usize { return -EINVAL; }
    // Fault in the result while the caller can still page it in, before committing.
    if !out.is_null() {
        let mut original = [0; size_of::<u64>()];
        if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut original, out as usize) } { return e; }
        if let Err(e) = unsafe { uaccess::try_copy_to_user(out as usize, &original) } { return e; }
    }
    let mut name = [0; STORE_MAX_KEY_LEN];
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut name[..key_len], key as usize) } { return e; }
    // A caller's pages may fault. Complete the copy before taking the store lock.
    let mut value = Vec::new();
    if value.try_reserve_exact(data_len).is_err() { return -ENOMEM; }
    value.resize(data_len, 0);
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut value, data as usize) } { return e; }
    store::with(|s| {
        let id = s.put_kv_ident(&name[..key_len], &value)?;
        Ok(if out.is_null() { 0 } else {
            unsafe { uaccess::try_copy_to_user(out as usize, &id.to_ne_bytes()) }.err().unwrap_or(0)
        })
    }).unwrap_or_else(|e| -errno(e))
}

extern "C" fn store_delete(key: *const u8, key_len: usize) -> i32 {
    probe_stack();
    status(store::with(|s| s.delete_kv(unsafe { bytes(key, key_len) })))
}

extern "C" fn store_list(prefix: *const u8, prefix_len: usize, out: *mut u8, cap: usize) -> i64 {
    probe_stack();
    let prefix = unsafe { bytes(prefix, prefix_len) };
    // One transaction for both passes, so the list that is copied is the list that was measured.
    let result = store::with(|s| {
        let mut need = 0usize;
        s.for_each_kv(prefix, |rec| need += rec.key().len() + 1)?;
        if need <= cap {
            let out = unsafe { bytes_mut(out, need) };
            let mut at = 0;
            s.for_each_kv(prefix, |rec| {
                let key = rec.key();
                if at + key.len() + 1 <= out.len() {
                    out[at..at + key.len()].copy_from_slice(key);
                    out[at + key.len()] = 0;
                    at += key.len() + 1;
                }
            })?;
        }
        Ok(need)
    });
    result.map_or_else(|e| -i64::from(errno(e)), |need| need as i64)
}

extern "C" fn store_alloc_ext(id: u64, bytes: u64, align_2m: u32, kind: u8, out_lba: *mut u64) -> i32 {
    probe_stack();
    match store::with(|s| s.alloc_extent(id, bytes, align_2m != 0, kind)) {
        Ok(extent) => {
            if !out_lba.is_null() {
                unsafe { out_lba.write(extent.start_block) };
            }
            0
        }
        Err(e) => -errno(e),
    }
}

/// Whole blocks straight from the store's device (VirtIO disk or RAM disk), under the store's
/// lock so no transaction is using the device at the same moment.
extern "C" fn store_read_ext(start_lba: u64, dst: *mut u8, len: usize) -> i32 {
    probe_stack();
    if len % STORE_BLOCK_SIZE != 0 {
        return -EINVAL;
    }
    status(store::with(|s| s.device().read_blocks(start_lba, unsafe { bytes_mut(dst, len) })))
}

extern "C" fn store_find_extent(id: u64, out_lba: *mut u64, out_blocks: *mut u64, out_byte_len: *mut u64) -> i32 {
    probe_stack();
    match store::with(|s| s.find_extent(id)) {
        Ok(Some(extent)) => {
            for (out, value) in [(out_lba, extent.start_block), (out_blocks, extent.block_count), (out_byte_len, extent.byte_len)] {
                if !out.is_null() {
                    unsafe { out.write(value) };
                }
            }
            0
        }
        Ok(None) => -ENOENT,
        Err(e) => -errno(e),
    }
}

/// The frame allocator's free 4 KiB frames, after the stacks of ended detached threads went
/// back: what an image compares before and after to see that tearing something down returned
/// its memory.
extern "C" fn pal_free_frames() -> u64 {
    probe_stack();
    sched::reap_zombies();
    mm::free_frames() as u64
}

// ---------------------------------------------------------------------------------------------
// Live patches and raw frames
// ---------------------------------------------------------------------------------------------

extern "C" fn ota_patch_poll(out_meta: *mut OtaPatchMeta, out_buf: *mut u8, cap: usize) -> i64 {
    probe_stack();
    // The first poll declares the consumer: from then on patches are queued, not refused.
    if let Err(e) = net_safe::attach_patch_consumer() {
        return -i64::from(errno(e));
    }
    let Some(total) = net_safe::next_patch_len() else { return 0 };
    let payload_len = total.saturating_sub(OtaPatchMeta::LEN);
    if payload_len > cap {
        return payload_len as i64;
    }
    let mut record: Vec<u8> = Vec::new();
    if record.try_reserve_exact(total).is_err() {
        return -i64::from(ENOMEM);
    }
    record.resize(total, 0);
    let Some(patch) = net_safe::take_patch(&mut record, 0) else { return 0 };
    let meta = OtaPatchMeta { seq: patch.seq, peer_ip: patch.peer.ip, peer_mac: patch.peer.mac, peer_port: patch.peer.port };
    // The payload as it was sent: the path, a NUL, the source.
    let payload_len = patch.path.len() + 1 + patch.source.len();
    if payload_len > cap {
        return -i64::from(EIO);
    }
    unsafe {
        if !out_meta.is_null() {
            out_meta.write(meta);
        }
        let out = bytes_mut(out_buf, payload_len);
        out[..patch.path.len()].copy_from_slice(patch.path);
        out[patch.path.len()] = 0;
        out[patch.path.len() + 1..].copy_from_slice(patch.source);
    }
    payload_len as i64
}

/// Makes the image the patch consumer (so the responder queues patches instead of refusing
/// them), then waits for the queue to move on from `last_seq`.
extern "C" fn pal_ota_patch_wait(last_seq: u32, timeout_ns: i64) -> u32 {
    probe_stack();
    if net_safe::attach_patch_consumer().is_err() {
        return last_seq;
    }
    net_safe::wait_patch(last_seq, timeout_ns)
}

extern "C" fn ota_patch_ack(meta: *const OtaPatchMeta, status: u16, detail: u32) -> i32 {
    probe_stack();
    if meta.is_null() {
        return -EINVAL;
    }
    let meta = unsafe { meta.read() };
    let peer = Endpoint::new(meta.peer_mac, meta.peer_ip, meta.peer_port);
    if net_safe::send_ack(&peer, OtaStatus::from_u16(status), meta.seq, detail) {
        0
    } else {
        -EIO
    }
}

/// The next frame the safe-mode responder left for the image's network stack: its length,
/// with the frame copied to `out` when it fits `cap` (a longer one stays queued), or 0 when
/// none came within `timeout_ns` (0: no wait; negative: no limit). The responder keeps the
/// receive queue (it must answer whatever the image does) and copies on what is not its own;
/// the first call declares the image a reader, and until then nothing is kept for it.
/// `-EINTR` when the calling thread was kicked out of its wait.
extern "C" fn net_rx_frame(out: *mut u8, cap: usize, timeout_ns: i64) -> i64 {
    probe_stack();
    if !net::is_up() {
        return -i64::from(ENOENT);
    }
    if out.is_null() {
        return -i64::from(EFAULT);
    }
    if let Err(e) = net_safe::attach_net_rx_consumer() {
        return -i64::from(errno(e));
    }
    let out = unsafe { bytes_mut(out, cap) };
    let deadline = (timeout_ns > 0).then(|| monotonic_ns().saturating_add(timeout_ns as u64));
    loop {
        let word = net_safe::net_rx_seq_word();
        let seq = word.load(Ordering::Acquire);
        match net_safe::try_recv_raw_frame(out) {
            net_safe::RawFrame::Frame(len) | net_safe::RawFrame::TooLong(len) => return len as i64,
            net_safe::RawFrame::Empty => {}
        }
        let Ok(left) = remaining(deadline).and_then(|left| if timeout_ns == 0 { Err(()) } else { Ok(left) }) else { return 0 };
        if sleep_on(word, seq, left) == -EINTR {
            return -i64::from(EINTR);
        }
    }
}

/// Sends one Ethernet frame. `-EAGAIN` when the device holds every transmit buffer at this
/// moment: the caller tries again shortly, nothing was sent.
extern "C" fn net_tx_frame(frame: *const u8, len: usize) -> i32 {
    probe_stack();
    if !net::is_up() {
        return -ENOENT;
    }
    if frame.is_null() || len > ETH_MAX_FRAME {
        return -EINVAL;
    }
    if net_safe::send_from_domain(unsafe { bytes(frame, len) }) {
        0
    } else {
        -EAGAIN
    }
}

/// Input events, oldest first: how many were copied to `out`. With none waiting it sleeps
/// until one comes or `timeout_ns` passes (0: no wait; negative: no limit). `-ENODEV` on a
/// machine without an input device, `-EINTR` when the calling thread was kicked.
extern "C" fn pal_input_poll_events(out: *mut VirtioInputEvent, cap: usize, timeout_ns: i64) -> i64 {
    probe_stack();
    if !input::is_up() {
        return -i64::from(ENODEV);
    }
    if out.is_null() || out as usize % core::mem::align_of::<VirtioInputEvent>() != 0 {
        return if cap == 0 { 0 } else { -i64::from(EFAULT) };
    }
    let out = unsafe { core::slice::from_raw_parts_mut(out, cap) };
    let deadline = (timeout_ns > 0).then(|| monotonic_ns().saturating_add(timeout_ns as u64));
    loop {
        let word = input::seq_word();
        let seq = word.load(Ordering::Acquire);
        let n = input::poll_events(out);
        if n != 0 || cap == 0 || timeout_ns == 0 {
            return n as i64;
        }
        let Ok(left) = remaining(deadline) else { return 0 };
        if sleep_on(word, seq, left) == -EINTR {
            return -i64::from(EINTR);
        }
    }
}

extern "C" fn pal_net_mac(out_mac: *mut u8) -> i32 {
    if !net::is_up() {
        return -ENOENT;
    }
    if out_mac.is_null() {
        return -EFAULT;
    }
    unsafe { bytes_mut(out_mac, 6) }.copy_from_slice(&net::mac());
    0
}

static WALL_CLOCK: AtomicWallClock = AtomicWallClock::new_fallback();
static CLOCK_WRITER: KLock<()> = KLock::new(());
static CLOCK_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static CENTURY_REG: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

fn init_wall_clock(bi: &BootInfo) {
    if CLOCK_READY.load(Ordering::Acquire) { return; }
    let _writer = CLOCK_WRITER.lock();
    if CLOCK_READY.load(Ordering::Relaxed) { return; }
    let century = if bi.acpi_rsdp_phys == 0 { 0 } else {
        unsafe { makepad_os_core::acpi::parse_fadt_from_rsdp(bi.acpi_rsdp_phys, acpi_reader()) }
            .ok().map(|f| f.rtc_century_reg).filter(|r| (0x0e..=0x7f).contains(r)).unwrap_or(0)
    };
    CENTURY_REG.store(century, Ordering::Relaxed);
    let valid = WALL_CLOCK_MIN_VALID_SECS..=WALL_CLOCK_MAX_VALID_SECS;
    let (secs, mono, source) = if valid.contains(&bi.boot_wall_secs) {
        (bi.boot_wall_secs, 0, WallClockSource::Uefi)
    } else if let Some(secs) = rtc::read_utc_secs(century) {
        (secs, monotonic_ns(), WallClockSource::CmosRtc)
    } else {
        (WALL_CLOCK_FALLBACK_SECS, 0, WallClockSource::Fallback)
    };
    WALL_CLOCK.seed(secs * NS_PER_SEC, mono, source, rtc::writable());
    CLOCK_READY.store(true, Ordering::Release);
}

pub extern "C" fn wall_clock_secs() -> u64 {
    init_wall_clock(crate::boot_info());
    wall_clock_ns() / NS_PER_SEC
}

extern "C" fn wall_clock_ns() -> u64 { WALL_CLOCK.now_ns(monotonic_ns()) }

extern "C" fn wall_clock_info(out: *mut WallClockInfo) -> i32 {
    if out.is_null() || !out.is_aligned() { return -EINVAL; }
    unsafe { out.write(WALL_CLOCK.snapshot(monotonic_ns())) };
    0
}

extern "C" fn wall_clock_adjust(offset: i64, threshold: u64, flags: u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    probe_stack();
    let _writer = CLOCK_WRITER.lock();
    match WALL_CLOCK.adjust(monotonic_ns(), offset, threshold, flags) {
        Ok(true) if flags & WALL_ADJ_FLAG_SYNC_RTC != 0 => {
            let info = WALL_CLOCK.snapshot(monotonic_ns());
            if info.flags & WALL_INFO_RTC_WRITABLE != 0 && !rtc::write_utc_secs(CENTURY_REG.load(Ordering::Relaxed), info.utc_ns / NS_PER_SEC) {
                drop(_writer);
                kprintln!("[time] CMOS RTC writeback failed");
            }
        }
        Err(e) => return -errno(e),
        _ => {}
    }
    0
}

extern "C" fn tpm_transceive(cmd: *const u8, len: usize, rsp: *mut u8, cap: usize) -> i32 {
    probe_stack();
    match crate::dev::tpm2::transceive(cmd, len, rsp, cap) {
        Ok(n) => n as i32,
        Err(HalError::NotFound) => -ENODEV,
        Err(e) => -errno(e),
    }
}

// ---------------------------------------------------------------------------------------------
// Version 8: USB class devices (`makepad_os_usb_class`, driven by the xHCI controller threads)
// ---------------------------------------------------------------------------------------------

/// Each entry touches its stack first, then hands its pointers to `makepad_os_usb_class::raw`,
/// which refuses null or misaligned ones; the image owns the memory it passes, as for every
/// other entry. Waits sleep on the class's futex word; transfers run on the controller thread.
macro_rules! usb_pal {
    ($($name:ident($($arg:ident: $t:ty),*) -> $r:ty => $f:ident;)*) => {$(
        extern "C" fn $name($($arg: $t),*) -> $r {
            probe_stack();
            // Safety: the PAL contract, the image passes memory it owns for the counts it gives.
            unsafe { usb_raw::$f::<UsbPlatform>($($arg),*) }
        }
    )*};
}

macro_rules! usb_pal_list {
    ($($name:ident: $t:ty => $f:ident;)*) => {$(
        extern "C" fn $name(out: *mut $t, cap: usize) -> usize {
            probe_stack();
            // Safety: the PAL contract, `out` holds `cap` records.
            unsafe { usb_raw::$f::<UsbPlatform>(out, cap) }
        }
    )*};
}

usb_pal_list! {
    usb_audio_list: UsbAudioDeviceInfo => audio_list;
    usb_midi_list: UsbMidiPortInfo => midi_list;
    usb_video_list: UsbVideoDeviceInfo => video_list;
    usb_blk_list: UsbBlkDeviceInfo => blk_list;
    usb_serial_list: UsbSerialPortInfo => serial_list;
    usb_device_list: UsbDeviceSummary => device_list;
}

usb_pal! {
    usb_audio_open(dev_id: u32, cfg: *const UsbAudioStreamCfg) -> i32 => audio_open;
    usb_audio_io(handle: u32, buf: *mut f32, frames: usize, timeout_ns: i64) -> i64 => audio_io;
    usb_midi_recv(out: *mut UsbMidiEvent, cap: usize, timeout_ns: i64) -> i64 => midi_recv;
    usb_midi_send(port_id: u32, packets: *const [u8; 4], count: usize) -> i64 => midi_send;
    usb_video_open(dev_id: u32, cfg: *const UsbVideoStreamCfg) -> i32 => video_open;
    usb_video_read_frame(handle: u32, meta: *mut UsbVideoFrameMeta, dst: *mut u8, cap: usize, timeout_ns: i64) -> i64 => video_read_frame;
    usb_blk_read(dev_id: u32, start_block: u64, dst: *mut u8, bytes: usize) -> i32 => blk_read;
    usb_blk_write(dev_id: u32, start_block: u64, src: *const u8, bytes: usize, flags: u32) -> i32 => blk_write;
    usb_serial_config(port_id: u32, cfg: *const UsbSerialConfig) -> i32 => serial_config;
    usb_serial_io(port_id: u32, buf: *mut u8, len: usize, flags: u32, timeout_ns: i64) -> i64 => serial_io;
    usb_device_xfer(dev_id: u32, req: *mut UsbXferReq) -> i32 => device_xfer;
}

extern "C" fn usb_audio_close(handle: u32) -> i32 {
    probe_stack();
    usb_raw::audio_close::<UsbPlatform>(handle)
}

extern "C" fn usb_video_close(handle: u32) -> i32 {
    probe_stack();
    usb_raw::video_close::<UsbPlatform>(handle)
}

extern "C" fn rt_core_ipi_count() -> u64 {
    sched::rt::rt_core_ipi_count()
}

// ---------------------------------------------------------------------------------------------
// Version 5: Hard-RT threads and the CPU topology
// ---------------------------------------------------------------------------------------------

fn rt_status(r: Result<(), RtError>) -> i32 {
    r.map_or_else(RtError::errno, |()| 0)
}

/// An RT thread of the image gets the image's thread-local block and a TCB on its stack, like
/// any JIT thread.
fn image_rt_tls() -> sched::rt::RtTls<'static> {
    sched::rt::RtTls { tls: unsafe { &*IMAGE_TLS.get() }, canary: random_u64() }
}

extern "C" fn pal_rt_thread_spawn(cfg: *const RtThreadConfig, entry: extern "C" fn(*mut u8), arg: *mut u8) -> u64 {
    if cfg.is_null() {
        return 0;
    }
    let cfg = unsafe { cfg.read_unaligned() };
    sched::rt::spawn(&cfg, &[sched::rt::RtEntry { entry, arg }], Some(image_rt_tls())).map_or(0, |h| h[0])
}

extern "C" fn pal_rt_thread_spawn_pair(cfg: *const RtThreadConfig, entry0: extern "C" fn(*mut u8), arg0: *mut u8, entry1: extern "C" fn(*mut u8), arg1: *mut u8, out_handles: *mut [u64; 2]) -> i32 {
    if cfg.is_null() || out_handles.is_null() {
        return -EFAULT;
    }
    let cfg = unsafe { cfg.read_unaligned() };
    let entries = [sched::rt::RtEntry { entry: entry0, arg: arg0 }, sched::rt::RtEntry { entry: entry1, arg: arg1 }];
    match sched::rt::spawn(&cfg, &entries, Some(image_rt_tls())) {
        Ok(handles) => {
            unsafe { out_handles.write_unaligned(handles) };
            0
        }
        Err(e) => e.errno(),
    }
}

extern "C" fn pal_rt_thread_stop(handle: u64) -> i32 {
    rt_status(sched::rt::stop(handle))
}

extern "C" fn pal_rt_thread_join(handle: u64, timeout_ns: i64) -> i32 {
    rt_status(sched::rt::join(handle, timeout_ns))
}

extern "C" fn pal_rt_thread_destroy(handle: u64) -> i32 {
    rt_status(sched::rt::destroy(handle))
}

extern "C" fn pal_rt_kick_watchdog() {
    sched::rt::kick_watchdog()
}

extern "C" fn pal_cpu_topology(out: *mut CpuTopoEntry, cap: usize) -> usize {
    let out = if out.is_null() || cap == 0 { &mut [][..] } else { unsafe { core::slice::from_raw_parts_mut(out, cap) } };
    sched::rt::cpu_topology(out)
}

// ---------------------------------------------------------------------------------------------
// Version 4: PCI Express devices, coherent DMA, device interrupts
// ---------------------------------------------------------------------------------------------

extern "C" fn pal_pci_device_count() -> u32 {
    probe_stack();
    pci::count()
}

extern "C" fn pal_pci_device_info(index: u32, out: *mut PciDeviceDesc) -> i32 {
    probe_stack();
    if out.is_null() {
        return -EFAULT;
    }
    match pci::info(index) {
        Ok(desc) => {
            unsafe { out.write_unaligned(desc) };
            0
        }
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_pci_config_read32(index: u32, offset: u16, out_val: *mut u32) -> i32 {
    probe_stack();
    if out_val.is_null() {
        return -EFAULT;
    }
    match pci::config_read32(index, offset) {
        Ok(v) => {
            unsafe { out_val.write_unaligned(v) };
            0
        }
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_pci_config_write32(index: u32, offset: u16, val: u32) -> i32 {
    probe_stack();
    status(pci::config_write32(index, offset, val))
}

extern "C" fn pal_pci_map_bar(index: u32, bar: u8, wc: u32, out_va: *mut u64, out_size: *mut u64) -> i32 {
    probe_stack();
    if out_va.is_null() || out_size.is_null() {
        return -EFAULT;
    }
    match pci::map_bar(index, bar, wc != 0) {
        Ok((va, size)) => {
            unsafe {
                out_va.write_unaligned(va);
                out_size.write_unaligned(size);
            }
            0
        }
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_pci_enable_irq(index: u32, entry: u16, out_handle: *mut u32) -> i32 {
    probe_stack();
    if out_handle.is_null() {
        return -EFAULT;
    }
    match pci::enable_irq(index, entry) {
        Ok(handle) => {
            unsafe { out_handle.write_unaligned(handle) };
            0
        }
        Err(e) => -errno(e),
    }
}

/// Sleeps until handle `handle`'s interrupt count is no longer `last_seq` and returns it (as a
/// non-negative number), or `-ETIMEDOUT` after `timeout_ns` (0: no wait; negative: no limit),
/// or `-EINTR` when the thread was kicked.
extern "C" fn pal_pci_irq_wait(handle: u32, last_seq: u32, timeout_ns: i64) -> i64 {
    probe_stack();
    let Some(word) = pci::irq_seq_word(handle) else { return -i64::from(EINVAL) };
    let deadline = (timeout_ns > 0).then(|| monotonic_ns().saturating_add(timeout_ns as u64));
    loop {
        let seq = word.load(Ordering::Acquire);
        if seq != last_seq {
            return i64::from(seq);
        }
        let Ok(left) = remaining(deadline).and_then(|left| if timeout_ns == 0 { Err(()) } else { Ok(left) }) else {
            return -i64::from(ETIMEDOUT);
        };
        if sleep_on(word, seq, left) == -EINTR {
            return -i64::from(EINTR);
        }
    }
}

extern "C" fn pal_dma_alloc(bytes: usize, flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32 {
    probe_stack();
    if out_va.is_null() || out_dma.is_null() {
        return -EFAULT;
    }
    match mm::dma::alloc(bytes, flags) {
        Ok((va, dma)) => {
            unsafe {
                out_va.write_unaligned(va);
                out_dma.write_unaligned(dma);
            }
            0
        }
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_dma_free(va: u64) -> i32 {
    probe_stack();
    status(mm::dma::free(va))
}

// ---------------------------------------------------------------------------------------------
// Version 6: hardware hypervisor & writable store extents (slots 61..=67)
// ---------------------------------------------------------------------------------------------

extern "C" fn pal_vm_create(flags: u32, out_vm_id: *mut u32) -> i32 {
    probe_stack();
    if thread_is_rt() != 0 {
        return -EPERM;
    }
    if out_vm_id.is_null() {
        return -EFAULT;
    }
    match hv_vmm::vm_create(flags) {
        Ok(id) => {
            unsafe { out_vm_id.write_unaligned(id) };
            0
        }
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_vm_map_mem(vm_id: u32, gpa: u64, len: u64, flags: u32, out_host_va: *mut u64) -> i32 {
    probe_stack();
    if thread_is_rt() != 0 {
        return -EPERM;
    }
    if out_host_va.is_null() {
        return -EFAULT;
    }
    match hv_vmm::vm_map_mem(vm_id, gpa, len, flags) {
        Ok(va) => {
            unsafe { out_host_va.write_unaligned(va) };
            0
        }
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_vm_vcpu_ctl(vm_id: u32, vcpu_id: u32, op: u32, arg_ptr: *mut u8, arg_len: usize) -> i32 {
    probe_stack();
    if thread_is_rt() != 0 {
        return -EPERM;
    }
    status(hv_vmm::vm_vcpu_ctl(vm_id, vcpu_id, op, arg_ptr, arg_len))
}

extern "C" fn pal_vm_vcpu_run(vm_id: u32, vcpu_id: u32, run: *mut VcpuRunState) -> i32 {
    probe_stack();
    if thread_is_rt() != 0 {
        return -EPERM;
    }
    if run.is_null() || (run as usize) % core::mem::align_of::<VcpuRunState>() != 0 {
        return -EFAULT;
    }
    let state = unsafe { &mut *run };
    status(hv_vmm::vm_vcpu_run(vm_id, vcpu_id, state))
}

extern "C" fn pal_vm_inject_irq(vm_id: u32, vcpu_id: u32, irq: *const IrqInject) -> i32 {
    probe_stack();
    if thread_is_rt() != 0 {
        return -EPERM;
    }
    if irq.is_null() {
        return -EFAULT;
    }
    let irq = unsafe { irq.read_unaligned() };
    status(hv_vmm::vm_inject_irq(vm_id, vcpu_id, irq))
}

extern "C" fn pal_vm_destroy(vm_id: u32) -> i32 {
    probe_stack();
    if thread_is_rt() != 0 {
        return -EPERM;
    }
    status(hv_vmm::vm_destroy(vm_id))
}

/// Writes `len` bytes (4 KiB multiple) starting at store block `start_lba` strictly inside a
/// previously allocated extent, flushing the block device when `flush != 0`.
extern "C" fn pal_store_write_ext(start_lba: u64, src: *const u8, len: usize, flush: u32) -> i32 {
    probe_stack();
    if len % STORE_BLOCK_SIZE != 0 || (len != 0 && src.is_null()) {
        return -EINVAL;
    }
    let data = unsafe { bytes(src, len) };
    status(store::with(|s| {
        if !data.is_empty() {
            let mut found = None;
            s.for_each_extent(|e| {
                if start_lba >= e.start_block && start_lba < e.start_block + e.block_count {
                    found = Some(*e);
                }
            })?;
            let e = found.ok_or(HalError::NotFound)?;
            s.write_extent(&e, start_lba - e.start_block, data)?;
        }
        if flush != 0 {
            s.flush()?;
        }
        Ok(())
    }))
}

// ---------------------------------------------------------------------------------------------
// The table, and the image
// ---------------------------------------------------------------------------------------------

/// The one table. Its data fields are filled in before the image's first thread exists and
/// never change afterwards.
static KERNEL_PAL: RacyCell<KernelPalTable> = RacyCell::new(KernelPalTable {
    magic: KERNEL_PAL_MAGIC,
    version: KERNEL_PAL_VERSION,
    cpu_count: 0,
    page_size: PAGE_SIZE,
    total_ram_bytes: 0,
    jit_eh_frame_hdr_va: 0,
    jit_eh_frame_hdr_len: 0,
    jit_image_base: 0,
    jit_image_len: 0,
    fb: FramebufferInfo { present: 0, format: 0, phys_base: 0, size: 0, width: 0, height: 0, stride_pixels: 0, bpp: 0 },
    fb_va: 0,
    jit_phdrs_va: 0,
    jit_phdrs_count: 0,
    jit_phdrs_entsize: 0,
    boot_slot: 0,
    boot_flags: 0,
    boot_epoch: 0,
    wx_reserve_unit,
    wx_protect_rx,
    wx_retire_unit,
    icache_sync,
    vm_map_anon,
    vm_unmap,
    vm_protect,
    vm_reserve_arena_4g,
    heap_alloc,
    heap_dealloc,
    heap_realloc,
    thread_spawn,
    thread_join,
    thread_detach,
    thread_current,
    thread_yield,
    thread_set_name,
    thread_get_name,
    thread_kick,
    thread_is_rt,
    futex_wait,
    futex_wake,
    monotonic_ns: pal_monotonic_ns,
    getrandom,
    sample_drain,
    install_fault_hook,
    console_write,
    kernel_exit,
    store_get,
    store_put,
    store_delete,
    store_list,
    store_alloc_ext,
    store_read_ext,
    store_find_extent,
    ota_patch_poll,
    ota_patch_ack,
    net_rx_frame,
    net_tx_frame,
    rt_core_ipi_count,
    free_frames: pal_free_frames,
    ota_patch_wait: pal_ota_patch_wait,
    input_poll_events: pal_input_poll_events,
    net_mac: pal_net_mac,
    wall_clock_secs,
    pci_device_count: pal_pci_device_count,
    pci_device_info: pal_pci_device_info,
    pci_config_read32: pal_pci_config_read32,
    pci_config_write32: pal_pci_config_write32,
    pci_map_bar: pal_pci_map_bar,
    pci_enable_irq: pal_pci_enable_irq,
    pci_irq_wait: pal_pci_irq_wait,
    dma_alloc: pal_dma_alloc,
    dma_free: pal_dma_free,
    rt_thread_spawn: pal_rt_thread_spawn,
    rt_thread_spawn_pair: pal_rt_thread_spawn_pair,
    rt_thread_stop: pal_rt_thread_stop,
    rt_thread_join: pal_rt_thread_join,
    rt_thread_destroy: pal_rt_thread_destroy,
    rt_kick_watchdog: pal_rt_kick_watchdog,
    cpu_topology: pal_cpu_topology,
    vm_create: pal_vm_create,
    vm_map_mem: pal_vm_map_mem,
    vm_vcpu_ctl: pal_vm_vcpu_ctl,
    vm_vcpu_run: pal_vm_vcpu_run,
    vm_inject_irq: pal_vm_inject_irq,
    vm_destroy: pal_vm_destroy,
    store_write_ext: pal_store_write_ext,
    wall_clock_ns, wall_clock_adjust, wall_clock_info, tpm_transceive,
    usb_audio_list, usb_audio_open, usb_audio_io, usb_audio_close,
    usb_midi_list, usb_midi_recv, usb_midi_send,
    usb_video_list, usb_video_open, usb_video_read_frame, usb_video_close,
    usb_blk_list, usb_blk_read, usb_blk_write,
    usb_serial_list, usb_serial_config, usb_serial_io,
    usb_device_list, usb_device_xfer,
    kernel_self_update_stage: crate::self_update::kernel_self_update_stage,
    kernel_self_update_kexec: crate::self_update::kernel_self_update_kexec,
    kernel_self_update_commit: crate::self_update::kernel_self_update_commit,
    kernel_self_update_status: crate::self_update::kernel_self_update_status,
    thread_set_sched, thread_current_cpu, thread_cpu_ns,
    reboot_mode, boot_notify,
    store_kv_open, store_read_kv_range, vm_map_store_kv, store_kv_close, store_seq, store_source_seq, vm_map_copy, store_put_ident, store_kv_stat,
});

/// The image file read from the store into anonymous memory of its own, which `release`
/// hands back once the image is loaded (or was refused): the loaded image is a copy.
struct StagedImage {
    base: u64,
    reserve: u64,
    len: usize,
}

impl StagedImage {
    fn from_store_key(key: &[u8]) -> Option<Self> {
        let len = store::with(|s| Ok(s.stat_kv(key)?.map(|rec| rec.byte_len as usize))).ok()??;
        if len == 0 {
            return None;
        }
        let reserve = (len as u64).checked_next_multiple_of(PAGE_SIZE)?;
        let base = vmm::vma_reserve_anon(0, reserve, PageFlags::READ.union(PageFlags::WRITE), false, false).ok()?;
        let staged = Self { base, reserve, len };
        let buf = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, len) };
        match store::with(|s| s.get_kv(key, buf)) {
            Ok(_) => Some(staged),
            Err(e) => {
                kprintln!("[jit] {} cannot be read from the store: {:?}", core::str::from_utf8(key).unwrap_or("?"), e);
                staged.release();
                None
            }
        }
    }

    fn decompress_mkplz4(src: &[u8], source: &str) -> Option<Self> {
        let hdr = match lz4_boot::parse_header(src, MAX_JIT_IMAGE_BYTES) {
            Ok(hdr) => hdr,
            Err(e) => {
                kprintln!("[jit] {} has an invalid MKPLZ401 header: {:?}", source, e);
                return None;
            }
        };
        let out_len = usize::try_from(hdr.uncompressed_len).ok().filter(|&n| n != 0)?;
        let reserve = (out_len as u64).checked_next_multiple_of(PAGE_SIZE)?;
        let base = vmm::vma_reserve_anon(0, reserve, PageFlags::READ.union(PageFlags::WRITE), false, false).ok()?;
        let staged = Self { base, reserve, len: out_len };
        let dst = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, out_len) };
        match lz4_boot::decompress_image(src, dst, MAX_JIT_IMAGE_BYTES) {
            Ok((_, written)) if written == out_len => {
                kprintln!("[jit] decompressed {} ({} KiB -> {} KiB)", source, src.len() >> 10, out_len >> 10);
                Some(staged)
            }
            Ok(_) => {
                kprintln!("[jit] {} MKPLZ401 decoded size mismatch", source);
                staged.release();
                None
            }
            Err(e) => {
                kprintln!("[jit] {} MKPLZ401 decompress failed: {:?}", source, e);
                staged.release();
                None
            }
        }
    }

    fn from_store() -> Option<Self> {
        let staged = Self::from_store_key(IMAGE_LZ4_KEY).or_else(|| Self::from_store_key(IMAGE_KEY))?;
        if lz4_boot::is_mkplz4(staged.bytes()) {
            let decompressed = Self::decompress_mkplz4(staged.bytes(), "the store");
            staged.release();
            return decompressed;
        }
        Some(staged)
    }

    fn bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.base as *const u8, self.len) }
    }

    fn release(self) {
        let _ = vmm::vma_unmap(self.base, self.reserve);
    }
}

/// Copies the image's segments into frames of their own, each page mapped with exactly its
/// segment's flags; what a segment has beyond its file bytes (`.bss`) becomes a demand-paged
/// reservation, so untouched zero pages cost nothing. `ParsedElf64` has checked the image
/// against the JIT host's address window first.
///
/// Page by page rather than `load_elf64_in_range`: that asks for each segment in one
/// contiguous run of frames, and the image's code is larger than the frame allocator's
/// largest block.
fn load_image(elf: &[u8]) -> Result<ParsedElf64, &'static str> {
    let parsed = ParsedElf64::parse_in_range(elf, EM_X86_64, VA_JIT_HOST_BASE, VA_JIT_HOST_END).map_err(|_| "not a static x86-64 executable inside the JIT host's address window")?;
    for seg in parsed.segments() {
        let flags = seg.page_flags().map_err(|_| "a writable and executable segment")?;
        let lo = seg.aligned_vaddr(PAGE_SIZE);
        let hi = (seg.vaddr + seg.memsz).next_multiple_of(PAGE_SIZE);
        let file_end = seg.vaddr + seg.filesz;
        let file_hi = if seg.filesz == 0 { lo } else { file_end.next_multiple_of(PAGE_SIZE) };
        let mut page = lo;
        while page < file_hi {
            let frame = mm::alloc_zeroed_frame().ok_or("out of memory")?;
            // The part of this page the file has bytes for.
            let (from, to) = (page.max(seg.vaddr), (page + PAGE_SIZE).min(file_end));
            if to > from {
                let src = &elf[(seg.offset + (from - seg.vaddr)) as usize..][..(to - from) as usize];
                unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), phys_to_virt(frame.0 + (from - page)), src.len()) };
            }
            vmm::map_image_page(page, frame, flags).map_err(|_| "a page of the image cannot be mapped")?;
            page += PAGE_SIZE;
        }
        if hi > file_hi {
            vmm::vma_reserve(file_hi, hi - file_hi, vmm::VmaKind::AnonRw, flags).map_err(|_| "no reservation for the image's zero pages")?;
        }
    }
    Ok(parsed)
}

/// Loads the resident JIT image, if the loader passed one (`BootInfo::initrd_*`) or the store
/// holds one, and starts its first thread at its entry point with the table. Returns that
/// thread's id.
///
/// The loader's copy stays where it is: a kexec hands the same `initrd_*` to the next kernel,
/// which starts the image from it again.
pub fn start_jit_host(bi: &BootInfo) -> Option<u64> {
    init_wall_clock(bi);
    if bi.initrd_phys != 0 && bi.initrd_len != 0 {
        let raw = unsafe { core::slice::from_raw_parts(phys_to_virt(bi.initrd_phys), bi.initrd_len as usize) };
        if lz4_boot::is_mkplz4(raw) {
            let staged = StagedImage::decompress_mkplz4(raw, "the loader")?;
            let tid = start_image(staged.bytes(), "the loader", bi);
            staged.release();
            return tid;
        }
        return start_image(raw, "the loader", bi);
    }
    let staged = StagedImage::from_store()?;
    let tid = start_image(staged.bytes(), "the store", bi);
    staged.release();
    tid
}

/// Loads the image file `elf` and starts its first thread; nothing of `elf` is referred to
/// once this returns.
fn start_image(elf: &[u8], source: &str, bi: &BootInfo) -> Option<u64> {
    let parsed = match load_image(elf) {
        Ok(parsed) => parsed,
        Err(why) => {
            kprintln!("[jit] the JIT image from {} was not started: {}", source, why);
            return None;
        }
    };
    // The program headers as `dl_iterate_phdr` hands them to the unwinder.
    let (phoff, phnum) = (u64::from_le_bytes(elf[32..40].try_into().unwrap_or([0; 8])) as usize, usize::from(u16::from_le_bytes([elf[56], elf[57]])));
    let mut phdrs: Vec<u8> = Vec::new();
    if phdrs.try_reserve_exact(phnum * ELF_PHDR_LEN).is_err() {
        kprintln!("[jit] no memory for the image's program headers");
        return None;
    }
    phdrs.extend_from_slice(&elf[phoff..phoff + phnum * ELF_PHDR_LEN]);
    let phdrs = phdrs.leak();
    let base = parsed.segments().iter().map(|s| s.vaddr).min().unwrap_or(VA_JIT_HOST_BASE);
    let end = parsed.segments().iter().map(|s| s.vaddr + s.memsz).max().unwrap_or(base);
    unsafe {
        *IMAGE_TLS.get() = parsed.tls;
        let pal = &mut *KERNEL_PAL.get();
        pal.cpu_count = percpu::cpu_count();
        pal.total_ram_bytes = mm::total_frames() as u64 * PAGE_SIZE;
        pal.jit_eh_frame_hdr_va = parsed.eh_frame_hdr_va;
        pal.jit_eh_frame_hdr_len = parsed.eh_frame_hdr_len;
        pal.jit_image_base = base;
        pal.jit_image_len = end - base;
        if bi.fb.present == 1 && bi.fb.bpp == 32 {
            // The screen is the image's from here on: the kernel console clears what it drew
            // and stays off it (a panic takes it back).
            console::release_framebuffer();
            pal.fb = bi.fb;
            pal.fb_va = VA_WC_BASE;
        }
        pal.jit_phdrs_va = phdrs.as_ptr() as u64;
        pal.jit_phdrs_count = phnum as u32;
        pal.jit_phdrs_entsize = ELF_PHDR_LEN as u32;
        pal.boot_slot = bi.boot_slot;
        pal.boot_flags = bi.boot_flags;
        pal.boot_epoch = bi.boot_epoch;
    }
    // The entry takes the table and never returns: `extern "C" fn(*const KernelPalTable) -> !`.
    let entry: extern "C" fn(*mut u8) = unsafe { core::mem::transmute(parsed.entry_va as usize) };
    let tid = sched::spawn_jit(entry, KERNEL_PAL.get() as *mut u8, JIT_STACK_MAX, &parsed.tls, random_u64(), true);
    match tid {
        Some(tid) => kprintln!("[jit] makepad-jit from {}: {} KiB at {:#x}, entry {:#x}, thread {}", source, (end - base) >> 10, base, parsed.entry_va, tid),
        None => kprintln!("[jit] no memory for the JIT image's first thread"),
    }
    tid
}
