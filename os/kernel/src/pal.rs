//! The kernel's side of the resident JIT image: loading `makepad-relax`, and the
//! `KernelPalTable` its C library layer calls.
//!
//! The image is a static Linux x86-64 executable linked at 1 GiB. It runs in ring 0 in the
//! kernel's own address space; a call through the table is a plain function call. Its threads
//! differ from kernel threads in what they run on (`sched::spawn_jit`): large demand-paged
//! stacks. Each PAL entry probes those pages before entering the kernel. A stack
//! fault can itself need the frame allocator and the reservation table, so it
//! must happen before acquiring their locks.

use crate::arch::x86_64::percpu;
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::uaccess;
use crate::arch::x86_64::cpu_power;
use crate::arch::x86_64::{cpuid, halt_forever, hardware_reboot, idt, outb, rdtsc, vmm as hv_vmm, RacyCell};
use crate::dev::{console, input, net, pci, xhci::UsbPlatform};
use makepad_os_core::abi::{
    UsbAudioDeviceInfo, UsbAudioStreamCfg, UsbBlkDeviceInfo, UsbDeviceSummary, UsbMidiEvent, UsbMidiPortInfo,
    PalCoreStat, PalSysTelemetry, PalThreadStat, PAL_ARCH_X86_64, PAL_TELEMETRY_ABI,
    UsbSerialConfig, UsbSerialPortInfo, UsbVideoDeviceInfo, UsbVideoFrameMeta, UsbVideoStreamCfg, UsbXferReq,
    USB_SERIAL_IO_POLL, USB_SERIAL_IO_WRITE, USB_XFER_CONTROL,
};
use makepad_os_usb_class::registry as usb;
use makepad_os_usb_class::telemetry::{list_threads, CachedMilliC, NET_IO, STORE_IO};
use crate::mm::{self, phys_to_virt, vmm, FrameClass, PAGE_SIZE};
use crate::sched::futex::{self, FutexWaitResult};
use crate::sched::mutex::KMutex;
use crate::sched::{self, TidError};
use crate::{entropy, net_safe, store};
use alloc::vec::Vec;
use core::alloc::Layout;
use core::arch::x86_64::{_rdrand64_step, _rdseed64_step};
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use makepad_os_core::abi::{
    check_home_io, HOME_BLOCK_SIZE, BootInfo, CpuTopoEntry, FramebufferInfo, H264EncodeRequest, IrqInject, KernelPalTable, StoreKvSnap, PalFaultHandler, PciDeviceDesc, RtThreadConfig, VcpuRunState, VirtioInputEvent, BOOT_FLAG_HW_CSPRNG, BOOT_FLAG_KVM,
    pal_absent, JIT_STACK_MAX, KERNEL_PAL_MAGIC, KERNEL_PAL_VERSION, OTA_PATCH_REPLY_TEXT_MAX, PAL_MAP_DECOMMIT, PAL_MAP_FIXED, PAL_MAP_FIXED_NOREPLACE, PAL_PROT_EXEC, PAL_PROT_READ, PAL_PROT_WRITE,
    VA_JIT_HOST_BASE, VA_JIT_HOST_END, VA_WC_BASE, WALL_CLOCK_FALLBACK_SECS, WX_ALIAS_DELTA,
};
use makepad_os_core::abi::{
    code_publish_end, store_pool_namespace, store_source_fence, StoreHold, StorePublishResult, PAL_CODE_SYNC_CHECKED, PAL_POOL_ROOT, PAL_STAGE_CHUNK_MAX,
    PAL_SELECTOR_LEN, STORE_HOLD_COLLECT, STORE_HOLD_LEASE, STORE_PUBLISH_COMMITTED, STORE_PUBLISH_INDETERMINATE, STORE_PUBLISH_MISMATCH,
};
use makepad_os_core::pool_wire::{PoolError, PublishOutcome, SelectorV2};
use makepad_os_core::aead::wipe_bytes;
use makepad_os_core::csprng::FastKeyErasureRng;
use makepad_os_core::elf::{ElfTlsInfo, ParsedElf64, EM_X86_64};
use makepad_os_core::hal::{CodeProt, CoreRole, HalError, PageFlags};
use makepad_os_core::{lz4_boot, self_update::{KernelInterfaces, PC_RESIDENT_KEYS}};
use makepad_os_core::{abi::WallClockInfo, wall_clock::*};
use crate::arch::x86_64::{acpi_reader, rtc, RankedKLock};
use makepad_os_core::lockdep::rank;
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::net_proto::{Endpoint, ETH_MAX_FRAME};
use makepad_os_core::ota::{OtaPatchMeta, OtaStatus};
use makepad_os_core::rt::RtError;
use makepad_os_core::store::{BlockDevice, KvStream, Store, STORE_BLOCK_SIZE, STORE_MAX_KEY_LEN};
use makepad_os_core::store::stage_table::StageTable;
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
const EBUSY: i32 = 16;
const EEXIST: i32 = 17;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const EROFS: i32 = 30;
const ENOSYS: i32 = 38;
const EBADMSG: i32 = 74;
const ETIMEDOUT: i32 = 110;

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
pub(crate) fn probe_stack() {
    // Hard-RT stacks are precommitted and can be smaller than PROBE_BYTES.
    if percpu::cpu_local().role() == CoreRole::HardRt { return; }
    let anchor = 0u8;
    let sp = &raw const anchor as u64;
    let mut below = PAGE_SIZE;
    while below <= PROBE_BYTES {
        unsafe { ((sp - below) as *const u8).read_volatile() };
        below += PAGE_SIZE;
    }
}

/// # Safety
/// Every bit pattern must be valid for T. Only use for plain integer ABI records.
/// The caller may fault and must hold no locks.
pub(crate) unsafe fn read_user<T: Copy>(src: *const T) -> Result<T, i32> {
    let mut value = core::mem::MaybeUninit::<T>::zeroed();
    // SAFETY: this is initialized byte storage until a complete copy succeeds.
    let bytes = unsafe { core::slice::from_raw_parts_mut(value.as_mut_ptr().cast(), size_of::<T>()) };
    unsafe { uaccess::try_copy_from_user(bytes, src as usize)? };
    Ok(unsafe { value.assume_init() })
}

/// # Safety
/// T has no implicit padding or uninitialized bytes. The destination must be
/// disjoint from the kernel buffer and the caller must hold no locks.
unsafe fn write_users<T: Copy>(dst: *mut T, values: &[T]) -> Result<(), i32> {
    let bytes = unsafe { core::slice::from_raw_parts(values.as_ptr().cast(), core::mem::size_of_val(values)) };
    unsafe { uaccess::try_copy_to_user(dst as usize, bytes) }
}

/// # Safety
/// As for write_users. Output pointers may be unaligned.
pub(crate) unsafe fn write_user<T: Copy>(dst: *mut T, value: &T) -> Result<(), i32> {
    unsafe { write_users(dst, core::slice::from_ref(value)) }
}

/// Check writable result slots (a record up to 256 bytes) before committing an operation
/// that cannot be undone. The final store must still use a faultable copy.
fn probe_output(dst: *mut u8, len: usize) -> Result<(), i32> {
    let mut buf = [0; 256];
    let bytes = buf.get_mut(..len).ok_or(-EINVAL)?;
    // SAFETY: private scratch space, no locks, no typed reads of caller data.
    unsafe {
        uaccess::try_copy_from_user(bytes, dst as usize)?;
        uaccess::try_copy_to_user(dst as usize, bytes)
    }
}

fn staging<T: Default + Clone>(len: usize) -> Result<Vec<T>, HalError> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| HalError::OutOfMemory)?;
    v.resize(len, T::default());
    Ok(v)
}

fn user_buffer(ptr: *const u8, len: usize) -> Result<Vec<u8>, i32> {
    if len != 0 && !uaccess::user_range_ok(ptr as usize, len) { return Err(-EFAULT); }
    staging(len).map_err(|e| -errno(e))
}

fn user_input(src: *const u8, len: usize) -> Result<Vec<u8>, i32> {
    let mut data = user_buffer(src, len)?;
    // SAFETY: the kernel owns this fresh buffer. Caller data may fault here.
    unsafe { uaccess::try_copy_from_user(&mut data, src as usize)? };
    Ok(data)
}

// ---------------------------------------------------------------------------------------------
// Virtual memory and code units
// ---------------------------------------------------------------------------------------------

extern "C" fn wx_reserve_unit(at_hint: u64, code_len: usize, rest_len: usize, out_rw_alias: *mut u64) -> u64 {
    probe_stack();
    match vmm::wx_reserve_unit(at_hint, code_len as u64, rest_len as u64) {
        Ok(base) => {
            if !out_rw_alias.is_null() && unsafe { write_user(out_rw_alias, &(base + WX_ALIAS_DELTA)) }.is_err() {
                let _ = vmm::wx_retire_unit(base, code_len as u64, rest_len as u64);
                return 0;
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
extern "C" fn icache_sync(_rx_addr: u64, _len: usize) {
    probe_stack();
}

/// Instruction fetch is coherent with stores on x86-64, and publishing changes no translation:
/// the code is written through its write alias into addresses no core has run yet, and handed
/// out by a release store that a reader acquires before it jumps. So no other core is
/// interrupted (the caps leave out `PAL_CODE_SYNC_ALL_CORES`, as on arm64 and as every other
/// x86-64 host gives it); a full fence orders the writes before the publication. Changing what
/// a mapping allows (`wx_protect_rx`) or taking frames away still shoots down every OsJit core.
/// Hard-RT cores run only the RT code slab.
extern "C" fn code_publish_sync(rx_addr: u64, len: usize) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    let end = match code_publish_end(rx_addr, len) { Ok(end) => end, Err(e) => return e };
    match vmm::vma_lookup(rx_addr) {
        Some(vma) if matches!(vma.kind, vmm::VmaKind::JitCode { .. }) && end <= vma.base + vma.len => {}
        _ => return -EFAULT,
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    0
}

extern "C" fn code_publish_caps() -> u32 {
    PAL_CODE_SYNC_CHECKED
}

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
        || mm::alloc_zeroed_order_for(FrameClass::Image, 0).map(|p| p.0), |pa| { let _ = mm::free_order(makepad_os_core::hal::PhysAddr(pa), 0); },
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

extern "C" fn vm_mincore(addr: u64, len: u64, out: *mut u8, out_len: u64) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    makepad_os_core::abi::mincore_chunks(addr, len, out, out_len, PAGE_SIZE, |base, bytes| {
        for (i, byte) in bytes.iter_mut().enumerate() {
            let va = base + i as u64 * PAGE_SIZE;
            // File-backed image pages have translations but no demand VMA.
            if vmm::translate(va).is_some() {
                *byte = 1;
                continue;
            }
            // A non-present leaf can still be reserved. A code write alias
            // shares the reservation of its executable view.
            match vmm::vma_lookup(va).map(|v| v.kind) {
                Some(vmm::VmaKind::AnonRw | vmm::VmaKind::KernelHeap | vmm::VmaKind::KernelStack | vmm::VmaKind::JitCode { .. }) => {}
                None if va.checked_sub(WX_ALIAS_DELTA).and_then(vmm::vma_lookup)
                    .is_some_and(|v| matches!(v.kind, vmm::VmaKind::JitCode { rw_alias: true })) => {}
                _ => return Err(-ENOMEM),
            }
            *byte = 0;
        }
        Ok(())
    }, |dst, bytes| {
        // SAFETY: private staging bytes, no VMM lock held. The copy fixes up faults.
        unsafe { uaccess::try_copy_to_user(dst as usize, bytes) }
    })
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

// PAL and kernel clients share allocators. Only return storage whose exact
// address and layout came from this PAL. Reserve space before copying out a
// DMA result or moving a heap block, without holding the lock across either.
struct PalAllocations<T> {
    live: Vec<T>,
    pending: usize,
}

impl<T: PartialEq> PalAllocations<T> {
    const fn new() -> Self {
        Self { live: Vec::new(), pending: 0 }
    }

    fn reserve(&mut self) -> bool {
        if self.live.try_reserve(self.pending + 1).is_err() { return false; }
        self.pending += 1;
        true
    }

    fn finish(&mut self, entry: Option<T>) {
        self.pending -= 1;
        if let Some(entry) = entry { self.live.push(entry); }
    }

    fn take(&mut self, entry: T) -> bool {
        let Some(i) = self.live.iter().position(|v| *v == entry) else { return false };
        self.live.swap_remove(i);
        true
    }
}

/// The kernel's heap may use the kernel's reserve. What it hands to the image may not.
fn image_may_take(bytes: usize) -> bool {
    mm::admits(FrameClass::Image, bytes.div_ceil(PAGE_SIZE as usize))
}

static PAL_HEAP: KMutex<PalAllocations<(usize, Layout)>, { rank::KMUTEX_LIFECYCLE }> = KMutex::new(PalAllocations::new());

extern "C" fn heap_alloc(size: usize, align: usize) -> *mut u8 {
    probe_stack();
    let Ok(layout) = Layout::from_size_align(size.max(1), align.max(1)) else { return core::ptr::null_mut() };
    if !image_may_take(layout.size()) || !PAL_HEAP.lock().reserve() { return core::ptr::null_mut(); }
    // SAFETY: the validated layout has a nonzero size.
    let ptr = unsafe { alloc::alloc::alloc(layout) };
    PAL_HEAP.lock().finish((!ptr.is_null()).then_some((ptr as usize, layout)));
    ptr
}

extern "C" fn heap_dealloc(ptr: *mut u8, size: usize, align: usize) {
    probe_stack();
    let Ok(layout) = Layout::from_size_align(size.max(1), align.max(1)) else { return };
    if PAL_HEAP.lock().take((ptr as usize, layout)) {
        // SAFETY: the successful removal grants sole ownership of this allocation.
        unsafe { alloc::alloc::dealloc(ptr, layout) };
    }
}

extern "C" fn heap_realloc(ptr: *mut u8, old_size: usize, align: usize, new_size: usize) -> *mut u8 {
    if ptr.is_null() { return heap_alloc(new_size, align); }
    probe_stack();
    let layout = |size: usize| Layout::from_size_align(size.max(1), align.max(1));
    let (Ok(old), Ok(new)) = (layout(old_size), layout(new_size)) else { return core::ptr::null_mut() };
    if new.size() > old.size() && !image_may_take(new.size()) { return core::ptr::null_mut(); }
    {
        let mut heap = PAL_HEAP.lock();
        if !heap.take((ptr as usize, old)) { return core::ptr::null_mut(); }
        heap.pending += 1; // keep the removed slot for the result
    }
    // SAFETY: the old block is ours and both layouts have the same alignment.
    let next = unsafe { alloc::alloc::realloc(ptr, old, new.size()) };
    PAL_HEAP.lock().finish(Some(if next.is_null() { (ptr as usize, old) } else { (next as usize, new) }));
    next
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
    probe_stack();
    sched::current_tid()
}

extern "C" fn thread_yield() {
    probe_stack();
    sched::yield_now();
}

extern "C" fn thread_set_name(ptr: *const u8, len: usize) {
    probe_stack();
    let mut name = [0; sched::thread::THREAD_NAME_MAX];
    let len = len.min(name.len());
    if unsafe { uaccess::try_copy_from_user(&mut name[..len], ptr as usize) }.is_ok() {
        sched::set_current_name(&name[..len]);
        usb::thread_named(sched::current_tid(), &name[..len]);
    }
}

extern "C" fn thread_get_name(tid: u64, out: *mut u8, cap: usize) -> usize {
    probe_stack();
    let name = sched::with_jit_thread(tid, |jit| *jit.name.lock());
    match name {
        Some((name, len)) => {
            let n = len.min(cap);
            unsafe { uaccess::try_copy_to_user(out as usize, &name[..n]) }.map_or(0, |()| n)
        }
        None => 0,
    }
}

extern "C" fn thread_kick(tid: u64) -> i32 {
    probe_stack();
    tid_status(sched::kick_by_tid(tid))
}

extern "C" fn thread_is_rt() -> u32 {
    probe_stack();
    u32::from(percpu::cpu_local().role() == CoreRole::HardRt)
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

/// One deadline across unrelated wakes. Only a negative PAL timeout
/// permits an indefinite wait. Always check once, including a zero timeout.
fn wait_event(word: &AtomicU32, timeout_ns: i64, timed_out: i64, mut ready: impl FnMut(u32) -> Option<i64>) -> i64 {
    let start = monotonic_ns();
    let mut seq = word.load(Ordering::Acquire);
    if let Some(value) = ready(seq) { return value; }
    let mut wait = |left| {
        if sleep_on(word, seq, left) == -EINTR { return Some(-i64::from(EINTR)); }
        seq = word.load(Ordering::Acquire);
        ready(seq)
    };
    if timeout_ns < 0 {
        loop {
            if let Some(value) = wait(None) { return value; }
        }
    }
    let timeout = timeout_ns as u64;
    poll_bounded(monotonic_ns, timeout, u32::MAX, || {
        let left = timeout.saturating_sub(monotonic_ns().wrapping_sub(start));
        if left == 0 { return Ok(Some(timed_out)); }
        Ok(wait(Some(left)))
    }, vmm::service_shootdown).unwrap_or(timed_out)
}

extern "C" fn futex_wake(addr: *const u32, count: u32) -> u32 {
    probe_stack();
    if addr as usize % 4 != 0 || !uaccess::user_range_ok(addr as usize, 4) {
        return 0;
    }
    futex::futex_wake_addr(addr as usize, count)
}

/// The running thread's class and core preference, through the scheduler's levels: background
/// work keeps to its share of the cores and yields to what the user waits for.
extern "C" fn thread_set_sched(class: u32, core_pref: u32) -> i32 {
    probe_stack();
    match (u8::try_from(class), u8::try_from(core_pref)) {
        (Ok(class), Ok(core_pref)) => sched::set_thread_sched(class, core_pref),
        _ => -EINVAL,
    }
}

extern "C" fn thread_current_cpu() -> u32 {
    probe_stack();
    sched::current_core()
}
/// `REBOOT_NORMAL` restarts the machine into the UEFI's default boot entry (a `BootNext` that
/// started MakepadOS is used up), once the store's writes are on the disk; a store that cannot
/// flush refuses the restart, so nothing written is lost. No other mode exists on x86-64.
extern "C" fn reboot_mode(mode: u32) -> i32 {
    probe_stack();
    use makepad_os_core::abi::{REBOOT_MODE_MAX, REBOOT_NORMAL};
    match mode {
        REBOOT_NORMAL => {
            match store::with(|s| s.flush()) {
                Ok(()) | Err(HalError::NotFound) => {}
                Err(e) => {
                    kprintln!("[pal] restart refused: the store did not flush ({:?})", e);
                    return -errno(e);
                }
            }
            kprintln!("[pal] restarting into the UEFI default boot entry");
            console::flush_serial_bounded(50_000_000);
            hardware_reboot()
        }
        m if m > REBOOT_MODE_MAX => -EINVAL,
        _ => -ENOSYS,
    }
}

enum BootEvent {
    FirstFrame,
    Verified,
    Unhealthy,
    UpdateBuilding,
}

impl BootEvent {
    const fn parse(role: CoreRole, event: u32) -> Result<Self, i32> {
        use makepad_os_core::abi::{BOOT_NOTIFY_APP_EXITED, BOOT_NOTIFY_APP_FAILED, BOOT_NOTIFY_APP_FIRST_FRAME, BOOT_NOTIFY_APP_VERIFIED, BOOT_NOTIFY_UPDATE_BUILDING};
        if matches!(role, CoreRole::HardRt) { return Err(-EPERM); }
        match event {
            BOOT_NOTIFY_APP_FIRST_FRAME => Ok(Self::FirstFrame),
            BOOT_NOTIFY_APP_VERIFIED => Ok(Self::Verified),
            BOOT_NOTIFY_APP_EXITED | BOOT_NOTIFY_APP_FAILED => Ok(Self::Unhealthy),
            BOOT_NOTIFY_UPDATE_BUILDING => Ok(Self::UpdateBuilding),
            _ => Err(-EINVAL),
        }
    }
}

enum BootNotifyAction { Steady, Rearm, Feed, None }

pub(crate) struct AppBoot {
    first_frame: bool,
    verified: bool,
    unhealthy: bool,
}

impl AppBoot {
    const INITIAL: Self = Self { first_frame: false, verified: false, unhealthy: false };

    pub(crate) const fn app_failsafe_disarmed(&self) -> bool {
        self.first_frame && !self.unhealthy
    }

    const fn notify(&mut self, event: BootEvent, trial: bool) -> BootNotifyAction {
        match event {
            BootEvent::FirstFrame => {
                if self.first_frame { return BootNotifyAction::None; }
                self.first_frame = true;
                if !trial && self.app_failsafe_disarmed() { return BootNotifyAction::Steady; }
            }
            BootEvent::Verified => self.verified = true,
            BootEvent::Unhealthy => {
                self.unhealthy = true;
                if !trial { return BootNotifyAction::Rearm; }
            }
            BootEvent::UpdateBuilding => {
                if makepad_os_core::abi::update_build_feeds_watchdog(trial, self.first_frame, self.unhealthy) { return BootNotifyAction::Feed; }
            }
        }
        BootNotifyAction::None
    }
}

// The kernel binary has no host test harness. Check the policy on every x86 build.
const _: () = {
    use makepad_os_core::abi::{BOOT_NOTIFY_APP_EXITED, BOOT_NOTIFY_APP_FAILED, BOOT_NOTIFY_APP_FIRST_FRAME, BOOT_NOTIFY_APP_VERIFIED, BOOT_NOTIFY_UPDATE_BUILDING};
    const fn event(raw: u32) -> BootEvent {
        let Ok(ev) = BootEvent::parse(CoreRole::OsJit, raw) else { panic!("invalid boot event") };
        ev
    }
    const fn check_failure(raw: u32) {
        let mut app = AppBoot::INITIAL;
        assert!(matches!(app.notify(BootEvent::FirstFrame, false), BootNotifyAction::Steady));
        assert!(matches!(app.notify(event(raw), false), BootNotifyAction::Rearm));
        assert!(!app.app_failsafe_disarmed());
        let mut trial = AppBoot::INITIAL;
        assert!(matches!(trial.notify(event(raw), true), BootNotifyAction::None));
        assert!(matches!(trial.notify(event(BOOT_NOTIFY_UPDATE_BUILDING), false), BootNotifyAction::None));
        assert!(matches!(trial.notify(BootEvent::FirstFrame, false), BootNotifyAction::None));
        assert!(!trial.app_failsafe_disarmed());
    }
    let mut app = AppBoot::INITIAL;
    assert!(matches!(app.notify(event(BOOT_NOTIFY_UPDATE_BUILDING), true), BootNotifyAction::None));
    assert!(matches!(app.notify(event(BOOT_NOTIFY_UPDATE_BUILDING), false), BootNotifyAction::Feed));
    assert!(!app.first_frame && !app.verified && !app.unhealthy);
    assert!(matches!(app.notify(event(BOOT_NOTIFY_APP_VERIFIED), false), BootNotifyAction::None));
    assert!(app.verified && !app.app_failsafe_disarmed());
    assert!(matches!(app.notify(event(BOOT_NOTIFY_APP_FIRST_FRAME), false), BootNotifyAction::Steady));
    assert!(matches!(app.notify(BootEvent::FirstFrame, false), BootNotifyAction::None));
    assert!(matches!(app.notify(event(BOOT_NOTIFY_UPDATE_BUILDING), false), BootNotifyAction::None));
    let mut trial = AppBoot::INITIAL;
    assert!(matches!(trial.notify(BootEvent::FirstFrame, true), BootNotifyAction::None));
    assert!(trial.app_failsafe_disarmed());
    check_failure(BOOT_NOTIFY_APP_EXITED);
    check_failure(BOOT_NOTIFY_APP_FAILED);
    assert!(matches!(BootEvent::parse(CoreRole::HardRt, BOOT_NOTIFY_APP_FIRST_FRAME), Err(e) if e == -EPERM));
    assert!(matches!(BootEvent::parse(CoreRole::OsJit, 0), Err(e) if e == -EINVAL));
};

// Serialize the decision and the timer change with trial handoff and commit.
pub(crate) static APP_BOOT: KMutex<AppBoot, { rank::KMUTEX_LIFECYCLE }> = KMutex::new(AppBoot::INITIAL);

extern "C" fn boot_notify(event: u32) -> i32 {
    probe_stack();
    use crate::arch::x86_64::watchdog;
    let ev = match BootEvent::parse(percpu::cpu_local().role(), event) {
        Ok(ev) => ev,
        Err(e) => return e,
    };
    let mut app = APP_BOOT.lock();
    // (a slot the UEFI loader tries is a trial too: a build may not renew it, though a first frame
    // or a failure is taken as on any boot)
    let trial = crate::self_update::trial_running()
        || matches!(ev, BootEvent::UpdateBuilding) && crate::boot_info().boot_flags & makepad_os_core::abi::BOOT_FLAG_TRIAL_BOOT != 0;
    if !app.first_frame && matches!(ev, BootEvent::FirstFrame) {
        log_shootdowns("by the app's first frame");
        if trial { kprintln!("[pal] app first frame seen (trial watchdog remains armed)"); }
    }
    match app.notify(ev, trial) {
        BootNotifyAction::Steady => {
            kprintln!("[pal] app first frame seen: the boot failsafe gives way to the steady-state watchdog");
            watchdog::system_steady();
        }
        BootNotifyAction::Rearm => {
            watchdog::ui_gone();
            let secs = crate::boot_info().net.watchdog_secs();
            if secs != 0 {
                watchdog::system_arm(secs);
                kprintln!("[pal] app unhealthy (event={}): boot failsafe watchdog re-armed ({}s)", event, secs);
            }
        }
        // (the failsafe's own feed: it renews nothing a supervisor judges)
        BootNotifyAction::Feed => watchdog::system_feed(),
        BootNotifyAction::None => {}
    }
    0
}

/// The trial has let go of the watchdog, by a commit or a jump that failed: an app that drew
/// meanwhile is watched from here on.
fn watch_after_trial() {
    let app = APP_BOOT.lock();
    if app.app_failsafe_disarmed() && !crate::self_update::trial_running() {
        crate::arch::x86_64::watchdog::system_steady();
    }
}

extern "C" fn pal_self_update_kexec(budget_ms: u32) -> i32 {
    let rc = crate::self_update::kernel_self_update_kexec(budget_ms);
    watch_after_trial();
    rc
}

extern "C" fn pal_self_update_commit() -> i32 {
    let rc = crate::self_update::kernel_self_update_commit();
    watch_after_trial();
    rc
}

/// How many TLB shootdowns reached other cores, for boot and launch timelines.
fn log_shootdowns(when: &str) {
    let (rounds, reloads) = vmm::tlb_shootdown_count();
    kprintln!("[vmm] {} TLB shootdown rounds {} ({} reloaded CR3)", rounds, when, reloads);
}

extern "C" fn thread_cpu_ns() -> u64 {
    probe_stack();
    sched::current_cpu_ns()
}

// ---------------------------------------------------------------------------------------------
// Version 16: telemetry. Hard-RT callers are refused.
// ---------------------------------------------------------------------------------------------

static PACKAGE_TEMP: CachedMilliC = CachedMilliC::new();

extern "C" fn sys_telemetry(out: *mut PalSysTelemetry) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt {
        return -EPERM;
    }
    let now = monotonic_ns();
    let record = PalSysTelemetry {
        abi_version: PAL_TELEMETRY_ABI,
        cpu_count: percpu::cpu_count(),
        uptime_ns: now,
        // SAFETY: filled in before the image's first thread exists, unchanged afterwards.
        total_ram_bytes: unsafe { (*KERNEL_PAL.get()).total_ram_bytes },
        free_ram_bytes: mm::free_frames() as u64 * PAGE_SIZE,
        store_read_bytes: STORE_IO.read_bytes.load(Ordering::Relaxed),
        store_write_bytes: STORE_IO.write_bytes.load(Ordering::Relaxed),
        store_read_ops: STORE_IO.read_ops.load(Ordering::Relaxed),
        store_write_ops: STORE_IO.write_ops.load(Ordering::Relaxed),
        net_rx_bytes: NET_IO.read_bytes.load(Ordering::Relaxed),
        net_tx_bytes: NET_IO.write_bytes.load(Ordering::Relaxed),
        pkg_temp_mc: PACKAGE_TEMP.get(now, cpu_power::read_cpu_temp_mc),
        fan_rpm: 0,
        gpu_busy_pct_x10: -1,
        _reserved: 0,
    };
    unsafe { write_user(out, &record) }.err().unwrap_or(0)
}

extern "C" fn cpu_core_stats(out: *mut PalCoreStat, cap: usize) -> usize {
    probe_stack();
    let total = percpu::cpu_count();
    for core in 0..total.min(u32::try_from(cap).unwrap_or(u32::MAX)) {
        let c = percpu::cpu(core);
        let now = monotonic_ns();
        let times = c.account.read(now);
        let tid = c.current_tid.load(Ordering::Relaxed);
        let record = PalCoreStat {
            core_id: core,
            phys_core_id: c.phys_core_id.load(Ordering::Relaxed),
            core_class: sched::pal_core_class(c),
            online: u8::from(c.online.load(Ordering::Acquire)),
            arch_tag: PAL_ARCH_X86_64,
            freq_mhz: cpu_power::core_mhz(core, now),
            temp_mc: i32::MIN,
            busy_ns: times.busy_ns,
            idle_ns: times.idle_ns,
            ctx_switches: times.ctx_switches,
            current_tid: if tid == c.idle_tid.load(Ordering::Relaxed) { 0 } else { tid },
            ..PalCoreStat::default()
        };
        if unsafe { write_user(out.wrapping_add(core as usize), &record) }.is_err() {
            return 0;
        }
    }
    total as usize
}

extern "C" fn thread_list_stats(out: *mut PalThreadStat, cap: usize) -> usize {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt {
        return 0;
    }
    list_threads(cap, sched::jit_thread_stats, |at, records| unsafe { write_users(out.wrapping_add(at), records) }.is_ok())
}

extern "C" fn pal_monotonic_ns() -> u64 {
    probe_stack();
    monotonic_ns()
}

static HW_CSPRNG_READY: AtomicBool = AtomicBool::new(false);

fn cpu_rng_word(step: impl Fn(&mut u64) -> i32) -> Option<u64> {
    let mut word = 0;
    for _ in 0..16 {
        if step(&mut word) == 1 { return Some(word); }
        core::hint::spin_loop();
    }
    None
}

fn reseed(rng: &mut FastKeyErasureRng) {
    // The IRQ guard keeps the feature checks and instructions on the same CPU.
    let max_leaf = cpuid(0, 0).0;
    if max_leaf >= 7 && cpuid(7, 0).1 & (1 << 18) != 0 {
        // SAFETY: CPUID.7.0:EBX.RDSEED is set. Only accept words with CF set.
        rng.mix_hardware_seed(b"x86:rdseed", || cpu_rng_word(|out| unsafe { _rdseed64_step(out) }));
    }
    if max_leaf >= 1 && cpuid(1, 0).2 & (1 << 30) != 0 {
        // SAFETY: CPUID.1:ECX.RDRAND is set. Only accept words with CF set.
        rng.mix_hardware_seed(b"x86:rdrand", || cpu_rng_word(|out| unsafe { _rdrand64_step(out) }));
    }
    let mut timers = [rdtsc().to_le_bytes(), monotonic_ns().to_le_bytes()];
    rng.mix_seed(b"x86:timers", timers.as_flattened(), 0);
    wipe_bytes(timers.as_flattened_mut());
    HW_CSPRNG_READY.store(rng.is_cryptographic(), Ordering::Release);
}

pub(crate) fn init_random() {
    reseed(&mut entropy::RNG.lock());
}

/// Device initialization supplies a complete TPM2_GetRandom sample before PAL publication.
pub(crate) fn mix_tpm_entropy(seed: &[u8; 32]) {
    let mut rng = entropy::RNG.lock();
    rng.mix_seed(b"x86:tpm2", seed, 256);
    HW_CSPRNG_READY.store(rng.is_cryptographic(), Ordering::Release);
}

pub(crate) fn random_u64() -> u64 {
    let mut bytes = [0; 8];
    entropy::fill(bytes.len(), reseed, |_, src| {
        bytes.copy_from_slice(src);
        Ok(())
    });
    let value = u64::from_le_bytes(bytes);
    wipe_bytes(&mut bytes);
    value
}

extern "C" fn getrandom(dst: *mut u8, len: usize) -> usize {
    if len != 0 && !uaccess::user_range_ok(dst as usize, len) { return 0; }
    probe_stack();
    entropy::fill(len, reseed, |off, bytes| {
        // SAFETY: the caller owns the destination range, and we hold no locks.
        unsafe { uaccess::try_copy_to_user(dst as usize + off, bytes) }
    })
}

extern "C" fn sample_drain(tid: u64, out_pc_fp: *mut [u64; 2], cap: usize) -> usize {
    probe_stack();
    let mut samples = [[0u64; 2]; sched::thread::SAMPLE_RING];
    let want = cap.min(samples.len());
    let n = sched::with_jit_thread(tid, |jit| jit.samples.drain(&mut samples[..want])).unwrap_or(0);
    unsafe { write_users(out_pc_fp, &samples[..n]) }.map_or(0, |()| n)
}

// ---------------------------------------------------------------------------------------------
// Faults, console, exit
// ---------------------------------------------------------------------------------------------

extern "C" fn install_fault_hook(cb: PalFaultHandler) {
    probe_stack();
    idt::set_image_fault_hook(cb);
}

/// Text for the kernel console (serial line, RAM ring and, while the kernel still has it, the
/// screen), as it comes and whatever its length. Bytes that are no UTF-8 are shown as `?`.
extern "C" fn console_write(ptr: *const u8, len: usize) {
    probe_stack();
    if !uaccess::user_range_ok(ptr as usize, len) { return; }
    let mut buf = [0; 1024];
    let mut off = 0;
    while off < len {
        let n = (len - off).min(buf.len());
        if unsafe { uaccess::try_copy_from_user(&mut buf[..n], ptr as usize + off) }.is_err() { return; }
        let mut rest = &buf[..n];
        while !rest.is_empty() {
            match core::str::from_utf8(rest) {
                Ok(text) => {
                    console::print(format_args!("{}", text));
                    off += rest.len();
                    break;
                }
                Err(e) => {
                    let (good, bad) = rest.split_at(e.valid_up_to());
                    console::print(format_args!("{}", core::str::from_utf8(good).unwrap_or("")));
                    off += good.len();
                    // Carry an incomplete codepoint over to the next copy.
                    if e.error_len().is_none() && off + bad.len() < len { break; }
                    let skip = e.error_len().unwrap_or(bad.len());
                    console::print(format_args!("?"));
                    off += skip;
                    rest = &bad[skip..];
                }
            }
        }
    }
}

/// The image is done. Under a hypervisor (the `makepad-kvm` monitor, or QEMU with its
/// `isa-debug-exit` device at the exit port) the run ends with its verdict there; bare metal
/// never touches that port. A run the port did not end (bare metal, or a hypervisor without
/// the device) records the exit and restarts the machine.
extern "C" fn kernel_exit(code: i32) -> ! {
    probe_stack();
    log_shootdowns("by the image's exit");
    discard_stage_streams();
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
    kprintln!("[EXIT] epoch={} the JIT image exited with {} (holding for OTA console)", bi.boot_epoch, code);
    crate::record_fatal(|w| {
        let _ = writeln!(w, "[EXIT] epoch={} the JIT image exited with {}", bi.boot_epoch, code);
    });
    if crate::arch::x86_64::time::tsc_khz() != 0 {
        crate::arch::x86_64::time::delay_us(20_000_000);
    }
    hardware_reboot()
}

// ---------------------------------------------------------------------------------------------
// makepad-store
// ---------------------------------------------------------------------------------------------

extern "C" fn store_seq() -> u64 {
    probe_stack();
    store::store_seq()
}
extern "C" fn store_source_seq() -> u64 {
    probe_stack();
    store::store_source_seq()
}

extern "C" fn store_get(key: *const u8, key_len: usize, out: *mut u8, cap: usize) -> i64 {
    probe_stack();
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -i64::from(EINVAL); }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let key_buf = &mut name[..key_len];
    if let Err(e) = unsafe { uaccess::try_copy_from_user(key_buf, key as usize) } { return i64::from(e); }
    let mut value = Vec::new();
    let result = store::with(|s| {
        let len = s.stat_kv(key_buf)?.ok_or(HalError::NotFound)?.byte_len as usize;
        if len <= cap {
            value = staging(len)?;
            s.get_kv(key_buf, &mut value)?;
        }
        Ok(len)
    });
    let len = match result { Ok(n) => n, Err(e) => return -i64::from(errno(e)) };
    unsafe { uaccess::try_copy_to_user(out as usize, &value) }.map_or_else(i64::from, |()| len as i64)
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

/// What one device read of a value fills: few commands, and a bounce buffer that stays small.
const KV_READ_CHUNK: usize = 512 << 10;

extern "C" fn store_read_kv_range(handle: u64, off: u64, out: *mut u8, len: usize) -> i64 {
    probe_stack();
    // Keep an extra reference until the copy finishes, even if another thread closes the handle.
    let Some((snap, mount)) = store::pins().lock().inc_reader(handle) else { return -i64::from(EBADF) };
    let read = || -> Result<usize, i32> {
        if store::mount_seq() != mount { return Err(EIO); }
        let count = len.min(u64::from(snap.byte_len).saturating_sub(off) as usize);
        if count == 0 { return Ok(0); }
        if !uaccess::user_range_ok(out as usize, count) { return Err(EFAULT); }
        // A read the block cache may hold goes through it under the store's lock. A larger one
        // takes the lock once to find the value's blocks (pinned by the handle, so never
        // rewritten) and reads whole blocks from the device without it.
        let mut extent = if count > store::LOCKED_READ_MAX { Some(store::kv_extent(&snap, mount).map_err(errno)?) } else { None };
        let head = (off % STORE_BLOCK_SIZE as u64) as usize;
        let mut bounce: Vec<u8> = staging((head + count).next_multiple_of(STORE_BLOCK_SIZE).min(KV_READ_CHUNK)).map_err(errno)?;
        let whole = off == 0 && count == snap.byte_len as usize;
        let mut crc = Crc32::new();
        let mut copied = 0;
        while copied < count {
            let at = off + copied as u64;
            let got = match &mut extent {
                Some(extent) => extent.read_at(at, &mut bounce),
                None => store::with(|s| {
                    if store::mount_seq() != mount { return Err(HalError::Io); }
                    let n = bounce.len().min(count - copied);
                    s.read_snapshot(&snap, at, &mut bounce[..n]).map(|n| 0..n)
                }),
            }.map_err(errno)?;
            let n = got.len().min(count - copied);
            if n == 0 { return Err(EIO); }
            let bytes = &bounce[got.start..got.start + n];
            if whole { crc.update(bytes); }
            unsafe { uaccess::try_copy_to_user(out as usize + copied, bytes) }.map_err(|e| -e)?;
            copied += n;
        }
        if store::mount_seq() != mount { return Err(EIO); }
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

extern "C" fn vm_map_store_kv(_: u64, _: u64, _: usize, _: u32, _: u32, _: u64) -> u64 {
    probe_stack();
    0
}

extern "C" fn store_put(key: *const u8, key_len: usize, data: *const u8, data_len: usize) -> i32 {
    store_put_ident(key, key_len, data, data_len, core::ptr::null_mut())
}

extern "C" fn store_put_ident(key: *const u8, key_len: usize, data: *const u8, data_len: usize, out: *mut u64) -> i32 {
    probe_stack();
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN || data_len > u32::MAX as usize { return -EINVAL; }
    // Fault in the result while the caller can still page it in, before committing.
    if !out.is_null() {
        if let Err(e) = probe_output(out.cast(), size_of::<u64>()) { return e; }
    }
    let mut name = [0; STORE_MAX_KEY_LEN];
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut name[..key_len], key as usize) } { return e; }
    let value = match user_input(data, data_len) { Ok(v) => v, Err(e) => return e };
    let key = &name[..key_len];
    let result = store::with(|s| {
        let protected = store::holds().lock().protects(key);
        let exists = protected && s.stat_kv(key)?.is_some();
        let allowed = store::holds().lock().check_put(key, exists);
        if let Err(e) = allowed { return Ok(Err(e)); }
        s.put_kv_ident(key, &value).map(Ok)
    });
    match result {
        Ok(Ok(id)) if !out.is_null() => unsafe { write_user(out, &id) }.err().unwrap_or(0),
        Ok(Ok(_)) => 0,
        Ok(Err(e)) => e,
        Err(e) => -errno(e),
    }
}

extern "C" fn store_delete(key: *const u8, key_len: usize) -> i32 {
    probe_stack();
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return -EINVAL; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut name[..key_len], key as usize) } { return e; }
    let key = &name[..key_len];
    checked_status(store::with(|s| {
        let allowed = store::holds().lock().check_delete(key);
        if let Err(e) = allowed { return Ok(Err(e)); }
        s.delete_kv(key).map(Ok)
    }))
}

extern "C" fn store_delete_prefix(prefix: *const u8, prefix_len: usize) -> i64 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -i64::from(EPERM); }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let prefix = match user_key(prefix, prefix_len, &mut name) { Ok(prefix) => prefix, Err(e) => return i64::from(e) };
    let deleted = store::with(|s| {
        let allowed = store::holds().lock().check_delete_prefix(prefix);
        if let Err(e) = allowed { return Ok(i64::from(e)); }
        s.delete_prefix(prefix).map(i64::from)
    });
    deleted.unwrap_or_else(|e| -i64::from(errno(e)))
}

// Streamed pool files (PAL v23).

/// The open `store_stage_*` streams. Locked only to file a stream or take it out, never across
/// the store or a copy from the caller; taken under STORE and never holds another lock.
static STAGE: RankedKLock<StageTable, STAGE_RANK> = RankedKLock::new(StageTable::new());
/// The one reusable chunk buffer: a write takes it and puts it back, a concurrent write stages
/// through one of its own. Freed when the last stream ends.
static STAGE_BOUNCE: RankedKLock<Option<Vec<u8>>, STAGE_RANK> = RankedKLock::new(None);
const STAGE_RANK: u8 = rank::IRQ_DEV + 3;

extern "C" fn store_stage_open(key: *const u8, key_len: usize, total_len: u64, out_handle: *mut u64) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let key = match user_key(key, key_len, &mut name) { Ok(key) => key, Err(e) => return e };
    if !key.starts_with(PAL_POOL_ROOT) { return -EINVAL; }
    if let Err(e) = probe_output(out_handle.cast(), size_of::<u64>()) { return e; }
    let opened = store::with(|s| {
        if !STAGE.lock().has_room() { return Ok(Err(-EAGAIN)); }
        if s.stat_kv(key)?.is_some() { return Ok(Err(-EEXIST)); }
        let allowed = store::holds().lock().check_put(key, false);
        if let Err(e) = allowed { return Ok(Err(e)); }
        let stream = s.begin_kv_stream(key, total_len)?;
        let filed = STAGE.lock().insert(stream, store::mount_seq());
        Ok(filed.map_err(|(stream, e)| {
            s.abort_kv_stream(stream);
            e
        }))
    });
    let handle = match opened {
        Ok(Ok(handle)) => handle,
        Ok(Err(e)) => return e,
        Err(e) => return -errno(e),
    };
    let rc = unsafe { write_user(out_handle, &handle) }.err().unwrap_or(0);
    if rc != 0 { end_stream(handle); }
    rc
}

extern "C" fn store_stage_write(handle: u64, data: *const u8, len: usize) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    let (mut stream, mount) = match STAGE.lock().checkout(handle) { Ok(taken) => taken, Err(e) => return e };
    let wrote = stage_chunk(&mut stream, mount, data, len);
    let filed = match wrote {
        Ok(()) => STAGE.lock().checkin(handle, stream),
        Err(_) => {
            STAGE.lock().drop_busy(handle);
            Err(stream)
        }
    };
    if let Err(stream) = filed { discard_stream(stream, mount); }
    wrote.err().unwrap_or(0)
}

/// Copies `len` caller bytes into the bounce buffer, then writes them to the stream's blocks.
fn stage_chunk(stream: &mut KvStream, mount: u64, data: *const u8, len: usize) -> Result<(), i32> {
    if len > PAL_STAGE_CHUNK_MAX { return Err(-EINVAL); }
    if len != 0 && !uaccess::user_range_ok(data as usize, len) { return Err(-EFAULT); }
    let taken = STAGE_BOUNCE.lock().take();
    let mut bounce = match taken {
        Some(bounce) => bounce,
        None => staging(PAL_STAGE_CHUNK_MAX).map_err(|e| -errno(e))?,
    };
    // Copy before taking STORE: the source itself can be a store-backed mapping.
    // SAFETY: the kernel owns the bounce buffer; caller data may fault here.
    let copied = unsafe { uaccess::try_copy_from_user(&mut bounce[..len], data as usize) };
    let wrote = copied.and_then(|()| match store::with(|s| {
        if mount != store::mount_seq() { return Ok(Err(-EBADF)); }
        s.write_kv_stream_chunk(stream, &bounce[..len]).map(Ok)
    }) {
        Ok(wrote) => wrote,
        Err(e) => Err(-errno(e)),
    });
    let spare = STAGE_BOUNCE.lock().replace(bounce);
    drop(spare);
    wrote
}

extern "C" fn store_stage_close(handle: u64, commit: u32, out_ident: *mut u64) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    let taken = STAGE.lock().remove(handle);
    let (stream, mount) = match taken { Ok(taken) => taken, Err(e) => return e };
    let probed = if commit != 0 && !out_ident.is_null() { probe_output(out_ident.cast(), size_of::<u64>()) } else { Ok(()) };
    let rc = if commit == 0 || probed.is_err() {
        discard_stream(stream, mount);
        probed.err().unwrap_or(0)
    } else {
        match store::with(|s| Ok(finish_stream(s, stream, mount))) {
            Ok(Ok(ident)) if !out_ident.is_null() => unsafe { write_user(out_ident, &ident) }.err().unwrap_or(0),
            Ok(Ok(_)) => 0,
            Ok(Err(e)) => e,
            Err(e) => -errno(e),
        }
    };
    free_idle_bounce();
    rc
}

/// Creates the stream's key in one commit, or discards it when the key appeared meanwhile or
/// the pool's rules now refuse it. The reservation ends either way.
fn finish_stream(s: &mut Store<'static, store::StoreDev>, stream: KvStream, mount: u64) -> Result<u64, i32> {
    if mount != store::mount_seq() { return Err(-EBADF); }
    let refused = match s.stat_kv(stream.key()) {
        Ok(Some(_)) => Some(-EEXIST),
        Ok(None) => store::holds().lock().check_put(stream.key(), false).err(),
        Err(e) => Some(-errno(e)),
    };
    if let Some(e) = refused {
        s.abort_kv_stream(stream);
        return Err(e);
    }
    s.finish_kv_stream(stream).map_err(|e| -errno(e))
}

/// Ends a stream without creating its key. One from an earlier mount ended with that mount.
fn discard_stream(stream: KvStream, mount: u64) {
    let _ = store::with(|s| {
        if mount == store::mount_seq() { s.abort_kv_stream(stream); }
        Ok(())
    });
}

fn end_stream(handle: u64) {
    let taken = STAGE.lock().remove(handle);
    if let Ok((stream, mount)) = taken { discard_stream(stream, mount); }
    free_idle_bounce();
}

fn free_idle_bounce() {
    let idle = STAGE.lock().is_empty();
    let spare = if idle { STAGE_BOUNCE.lock().take() } else { None };
    drop(spare);
}

/// Discards every open stream when the image exits.
fn discard_stage_streams() {
    loop {
        let taken = STAGE.lock().take_any();
        let Some((stream, mount)) = taken else { break };
        discard_stream(stream, mount);
    }
    free_idle_bounce();
}

/// The status of a store step the code pool's rules may refuse first (`Ok(Err(-errno))`).
fn checked_status(result: Result<Result<(), i32>, HalError>) -> i32 {
    match result {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e,
        Err(e) => -errno(e),
    }
}

/// A key of 1..=`STORE_MAX_KEY_LEN` bytes, copied from the caller.
fn user_key(key: *const u8, key_len: usize, buf: &mut [u8; STORE_MAX_KEY_LEN]) -> Result<&[u8], i32> {
    if key_len == 0 || key_len > STORE_MAX_KEY_LEN { return Err(-EINVAL); }
    unsafe { uaccess::try_copy_from_user(&mut buf[..key_len], key as usize)? };
    Ok(&buf[..key_len])
}

fn user_selector(src: *const u8) -> Result<[u8; PAL_SELECTOR_LEN], i32> {
    let mut bytes = [0; PAL_SELECTOR_LEN];
    unsafe { uaccess::try_copy_from_user(&mut bytes, src as usize)? };
    Ok(bytes)
}

extern "C" fn store_compare_publish(key: *const u8, key_len: usize, expected: *const u8, candidate: *const u8, source_seq: u64, out: *mut StorePublishResult) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let key = match user_key(key, key_len, &mut name) { Ok(key) => key, Err(e) => return e };
    let expected = match (!expected.is_null()).then(|| user_selector(expected)).transpose() { Ok(bytes) => bytes, Err(e) => return e };
    let candidate = match user_selector(candidate) { Ok(bytes) => bytes, Err(e) => return e };
    // Fault in the result while the caller can still page it in, before committing.
    if !out.is_null() {
        if let Err(e) = probe_output(out.cast(), size_of::<StorePublishResult>()) { return e; }
    }
    let mut result = StorePublishResult::ZERO;
    let status = store::with(|s| {
        let named = store::holds().lock().protect(key);
        if let Err(e) = named { return Ok(e); }
        result.source_seq = store::store_source_seq();
        let fence = store_source_fence(source_seq, result.source_seq, s.source_generation());
        let outcome = s.compare_put_selector(key, expected.as_ref().map(|b| b.as_slice()), fence, &candidate);
        Ok(publish_status(outcome, key, &mut result))
    }).unwrap_or_else(|e| -errno(e));
    result.store_seq = store::store_seq();
    if status >= 0 && !out.is_null() {
        if let Err(e) = unsafe { write_user(out, &result) } { return e; }
    }
    status
}

/// A conditional publish's `STORE_PUBLISH_*` status or negative errno. A write that began
/// fences the pool's collector.
fn publish_status(outcome: Result<PublishOutcome, PoolError>, key: &[u8], result: &mut StorePublishResult) -> i32 {
    match outcome {
        Ok(PublishOutcome::Committed { generation }) => {
            store::holds().lock().published(key);
            result.generation = generation;
            STORE_PUBLISH_COMMITTED
        }
        Ok(PublishOutcome::Unchanged { observed }) => {
            if let Some(bytes) = observed.and_then(|selector| selector.encode().ok()) {
                result.observed = bytes;
                result.observed_len = PAL_SELECTOR_LEN as u32;
            }
            STORE_PUBLISH_MISMATCH
        }
        Ok(PublishOutcome::Unknown) => {
            store::holds().lock().published(key);
            STORE_PUBLISH_INDETERMINATE
        }
        Err(PoolError::Wire(_)) => -EBADMSG,
        Err(PoolError::NoSpace) => -ENOSPC,
        Err(PoolError::ReadOnly) => -EROFS,
        Err(_) => -EIO,
    }
}

extern "C" fn store_hold(kind: u32, pool: *const u8, pool_len: usize, key: *const u8, key_len: usize, out: *mut StoreHold) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    let mut pool_name = [0; STORE_MAX_KEY_LEN];
    let pool = match user_key(pool, pool_len, &mut pool_name) { Ok(key) => key, Err(e) => return e };
    if let Err(e) = store_pool_namespace(pool) { return e; }
    let mut key_name = [0; STORE_MAX_KEY_LEN];
    let key = match key_len { 0 => &[][..], _ => match user_key(key, key_len, &mut key_name) { Ok(key) => key, Err(e) => return e } };
    // The handle is the only way to release the hold.
    if let Err(e) = probe_output(out.cast(), size_of::<StoreHold>()) { return e; }
    let mut hold = StoreHold::ZERO;
    let taken = store::with(|s| {
        if matches!(kind, STORE_HOLD_LEASE | STORE_HOLD_COLLECT) {
            match s.stat_kv(pool)? {
                Some(rec) if rec.byte_len as usize == PAL_SELECTOR_LEN => {
                    s.get_kv(pool, &mut hold.selector)?;
                    if SelectorV2::decode(&hold.selector).is_err() { return Ok(Err(-EBADMSG)); }
                    hold.selector_len = PAL_SELECTOR_LEN as u32;
                }
                Some(_) => return Ok(Err(-EBADMSG)),
                None if kind == STORE_HOLD_LEASE => return Ok(Err(-ENOENT)),
                None => {}
            }
        }
        let bytes = if kind == STORE_HOLD_LEASE { &hold.selector[..] } else { key };
        let handle = store::holds().lock().hold(kind, pool, bytes);
        Ok(handle)
    });
    hold.handle = match taken {
        Ok(Ok(handle)) => handle,
        Ok(Err(e)) => return e,
        Err(HalError::Corrupt) => return -EBADMSG,
        Err(e) => return -errno(e),
    };
    if let Err(e) = unsafe { write_user(out, &hold) } {
        let _ = store::holds().lock().release(hold.handle);
        return e;
    }
    0
}

extern "C" fn store_release(handle: u64) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    store::holds().lock().release(handle).err().unwrap_or(0)
}

extern "C" fn store_list_holds(pool: *const u8, pool_len: usize, out: *mut u8, cap: usize) -> i64 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -i64::from(EPERM); }
    let mut pool_name = [0; STORE_MAX_KEY_LEN];
    let pool = match user_key(pool, pool_len, &mut pool_name) { Ok(key) => key, Err(e) => return i64::from(e) };
    // Listed into a kernel buffer under the lock and copied out after it; a hold that came or
    // went between sizing and listing sizes again.
    let mut list = Vec::new();
    loop {
        let need = match store::holds().lock().list(pool, &mut list) { Ok(n) => n, Err(e) => return i64::from(e) };
        if need == 0 || need > cap { return need as i64; }
        if need <= list.len() {
            return unsafe { uaccess::try_copy_to_user(out as usize, &list[..need]) }.map_or_else(i64::from, |()| need as i64);
        }
        list = match staging(need) { Ok(v) => v, Err(e) => return -i64::from(errno(e)) };
    }
}

extern "C" fn store_collect_delete(handle: u64, key: *const u8, key_len: usize) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    let key = match user_key(key, key_len, &mut name) { Ok(key) => key, Err(e) => return e };
    checked_status(store::with(|s| {
        let allowed = store::holds().lock().check_collect_delete(handle, key);
        if let Err(e) = allowed { return Ok(Err(e)); }
        s.delete_kv(key).map(Ok)
    }))
}

extern "C" fn store_list(prefix: *const u8, prefix_len: usize, out: *mut u8, cap: usize) -> i64 {
    probe_stack();
    if prefix_len > STORE_MAX_KEY_LEN { return 0; }
    let mut name = [0; STORE_MAX_KEY_LEN];
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut name[..prefix_len], prefix as usize) } { return i64::from(e); }
    let prefix = &name[..prefix_len];
    let mut list = Vec::new();
    // One transaction for both passes, so the list that is copied is the list that was measured.
    let result = store::with(|s| {
        let mut need = 0usize;
        s.for_each_kv(prefix, |rec| need += rec.key().len() + 1)?;
        if need <= cap {
            list = staging(need)?;
            let out = &mut list;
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
    let need = match result { Ok(n) => n, Err(e) => return -i64::from(errno(e)) };
    unsafe { uaccess::try_copy_to_user(out as usize, &list) }.map_or_else(i64::from, |()| need as i64)
}

/// A VM volume of 0 bytes is freed (`Store::alloc_or_free_extent`).
extern "C" fn store_alloc_ext(id: u64, bytes: u64, align_2m: u32, kind: u8, out_lba: *mut u64) -> i32 {
    probe_stack();
    if !out_lba.is_null() {
        if let Err(e) = probe_output(out_lba.cast(), size_of::<u64>()) { return e; }
    }
    match store::with(|s| s.alloc_or_free_extent(id, bytes, align_2m != 0, kind)) {
        Ok(start) => {
            if !out_lba.is_null() {
                if let Err(e) = unsafe { write_user(out_lba, &start) } { return e; }
            }
            0
        }
        Err(e) => -errno(e),
    }
}

extern "C" fn home_block_info(size: *mut u32, count: *mut u64) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let Some((_, blocks)) = store::home_device() else { return -ENODEV };
    // SAFETY: integer outputs use the faultable user copy outside any device lock.
    unsafe {
        write_user(size, &HOME_BLOCK_SIZE).and_then(|_| write_user(count, &blocks)).err().unwrap_or(0)
    }
}

extern "C" fn home_block_read(lba: u64, count: u32, dst: *mut u8, len: usize) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let Some((mut dev, blocks)) = store::home_device() else { return -ENODEV };
    if let Err(e) = check_home_io(blocks, lba, count, len) { return e; }
    let mut buf = match user_buffer(dst, len) { Ok(b) => b, Err(e) => return e };
    if let Err(e) = dev.read_blocks(lba, &mut buf) { return -errno(e); }
    // SAFETY: the initialized staging buffer is private and the device lock is released.
    unsafe { uaccess::try_copy_to_user(dst as usize, &buf) }.err().unwrap_or(0)
}

extern "C" fn home_block_write(lba: u64, count: u32, src: *const u8, len: usize) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let Some((mut dev, blocks)) = store::home_device() else { return -ENODEV };
    if let Err(e) = check_home_io(blocks, lba, count, len) { return e; }
    let data = match user_input(src, len) { Ok(b) => b, Err(e) => return e };
    status(dev.write_blocks(lba, &data))
}

extern "C" fn home_block_flush() -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    let Some((mut dev, _)) = store::home_device() else { return -ENODEV };
    status(dev.flush())
}

#[cfg(feature = "selftest")]
pub(crate) fn test_home_bounds() -> Result<(), &'static str> {
    // Null guest pointers prove rejection happens before any user copy.
    let null = core::ptr::null_mut();
    let len = HOME_BLOCK_SIZE as usize;
    let Some((mut dev, blocks)) = store::home_device() else {
        if home_block_info(core::ptr::null_mut(), core::ptr::null_mut()) != -ENODEV
            || home_block_read(0, 1, null, len) != -ENODEV || home_block_write(0, 1, null, len) != -ENODEV
            || home_block_flush() != -ENODEV { return Err("missing Home did not return ENODEV"); }
        return Ok(());
    };
    for (lba, count) in [(blocks, 1), (blocks - 1, 2), (u64::MAX, 2)] {
        let bytes = len * count as usize;
        if home_block_read(lba, count, null, bytes) != -EINVAL || home_block_write(lba, count, null, bytes) != -EINVAL {
            return Err("Home boundary did not return EINVAL");
        }
    }
    dev.read_blocks(blocks - 1, &mut [0; HOME_BLOCK_SIZE as usize]).map_err(|_| "last Home block unreadable")
}

/// Whole blocks straight from the store's device. A large read waits for the device outside
/// the store's lock, so readers on many cores overlap (`store::read_blocks`).
extern "C" fn store_read_ext(start_lba: u64, dst: *mut u8, len: usize) -> i32 {
    probe_stack();
    if len % STORE_BLOCK_SIZE != 0 {
        return -EINVAL;
    }
    let mut buf = match user_buffer(dst, len) { Ok(b) => b, Err(e) => return e };
    match store::read_blocks(start_lba, &mut buf) {
        Ok(()) => unsafe { uaccess::try_copy_to_user(dst as usize, &buf) }.err().unwrap_or(0),
        Err(e) => -errno(e),
    }
}

extern "C" fn store_find_extent(id: u64, out_lba: *mut u64, out_blocks: *mut u64, out_byte_len: *mut u64) -> i32 {
    probe_stack();
    match store::with(|s| s.find_extent(id)) {
        Ok(Some(extent)) => {
            for (out, value) in [(out_lba, extent.start_block), (out_blocks, extent.block_count), (out_byte_len, extent.byte_len)] {
                if !out.is_null() {
                    if let Err(e) = unsafe { write_user(out, &value) } { return e; }
                }
            }
            0
        }
        Ok(None) => -ENOENT,
        Err(e) => -errno(e),
    }
}

/// The frame allocator's free 4 KiB frames, after the stacks of ended detached threads and the
/// heap's warm blocks went back: what an image compares before and after to see that tearing
/// something down returned its memory.
extern "C" fn pal_free_frames() -> u64 {
    probe_stack();
    sched::reap_zombies();
    mm::heap::trim_warm();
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
    // The PAL substitutes a single NUL for the wire format's u16 path length.
    let payload_len = total.saturating_sub(OtaPatchMeta::LEN + 1);
    if payload_len > cap {
        return payload_len as i64;
    }
    if !uaccess::user_range_ok(out_buf as usize, payload_len) { return -i64::from(EFAULT); }
    let Ok(mut record) = staging(total) else { return -i64::from(ENOMEM) };
    let Some(patch) = net_safe::take_patch(&mut record, 0) else { return 0 };
    let meta = OtaPatchMeta { seq: patch.seq, peer_ip: patch.peer.ip, peer_mac: patch.peer.mac, peer_port: patch.peer.port };
    let path_len = patch.path.len();
    let payload_len = path_len + 1 + patch.source.len();
    if payload_len > cap {
        return -i64::from(EIO);
    }
    if !out_meta.is_null() {
        if let Err(e) = unsafe { write_user(out_meta, &meta) } { return i64::from(e); }
    }
    let payload = &mut record[OtaPatchMeta::LEN..];
    payload.copy_within(2..2 + path_len, 1);
    payload[1 + path_len] = 0;
    if let Err(e) = unsafe { uaccess::try_copy_to_user(out_buf as usize, &payload[1..1 + payload_len]) } { return i64::from(e); }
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
    let Ok(meta) = (unsafe { read_user(meta) }) else { return -EFAULT };
    let peer = Endpoint::new(meta.peer_mac, meta.peer_ip, meta.peer_port);
    if net_safe::send_patch_ack(&peer, OtaStatus::from_u16(status), meta.seq, detail) {
        0
    } else {
        -EIO
    }
}

/// `ota_patch_ack` with `text` after the verdict (`KernelPalTable::ota_patch_reply`).
extern "C" fn ota_patch_reply(meta: *const OtaPatchMeta, status: u16, text: *const u8, text_len: usize) -> i32 {
    probe_stack();
    if meta.is_null() || text_len > OTA_PATCH_REPLY_TEXT_MAX {
        return -EINVAL;
    }
    let Ok(meta) = (unsafe { read_user(meta) }) else { return -EFAULT };
    // `Arc` has no fallible constructor. What its small block may take is in the kernel's
    // reserve, which is whole when the image is admitted.
    if !image_may_take(text_len) { return -ENOMEM; }
    let text = match user_input(text, text_len) {
        Ok(text) => alloc::sync::Arc::<[u8]>::from(text),
        Err(e) => return e,
    };
    let peer = Endpoint::new(meta.peer_mac, meta.peer_ip, meta.peer_port);
    if net_safe::send_patch_reply(&peer, OtaStatus::from_u16(status), meta.seq, text) {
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
    let mut buf = [0; ETH_MAX_FRAME];
    let cap = cap.min(buf.len());
    if !uaccess::user_range_ok(out as usize, cap) { return -i64::from(EFAULT); }
    wait_event(net_safe::net_rx_seq_word(), timeout_ns, 0, |_| {
        match net_safe::try_recv_raw_frame(&mut buf[..cap]) {
            net_safe::RawFrame::Frame(len) => {
                let rc = unsafe { uaccess::try_copy_to_user(out as usize, &buf[..len]) };
                if rc.is_ok() { NET_IO.note_read(len); }
                Some(rc.map_or_else(i64::from, |()| len as i64))
            }
            net_safe::RawFrame::TooLong(len) => Some(len as i64),
            net_safe::RawFrame::Empty => None,
        }
    })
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
    let mut buf = [0; ETH_MAX_FRAME];
    if let Err(e) = unsafe { uaccess::try_copy_from_user(&mut buf[..len], frame as usize) } { return e; }
    if net_safe::send_from_domain(&buf[..len]) {
        NET_IO.note_write(len);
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
    crate::arch::x86_64::watchdog::ui_polled(timeout_ns);
    // Return a batch at a time. Any further events stay in the device queues.
    let mut events = [VirtioInputEvent::new(0, 0, 0); PAGE_SIZE as usize / size_of::<VirtioInputEvent>()];
    let cap = cap.min(events.len());
    if !uaccess::user_range_ok(out as usize, cap * size_of::<VirtioInputEvent>()) { return -i64::from(EFAULT); }
    wait_event(input::seq_word(), timeout_ns, 0, |_| {
        let n = input::poll_events(&mut events[..cap]);
        if n == 0 && cap != 0 { return None; }
        let rc = unsafe { write_users(out, &events[..n]) };
        Some(rc.map_or_else(i64::from, |()| n as i64))
    })
}

extern "C" fn pal_net_mac(out_mac: *mut u8) -> i32 {
    probe_stack();
    if !net::is_up() {
        return -ENOENT;
    }
    if out_mac.is_null() {
        return -EFAULT;
    }
    unsafe { write_users(out_mac, &net::mac()) }.err().unwrap_or(0)
}

extern "C" fn pal_net_link_mbps() -> u32 {
    probe_stack();
    net::link_mbps()
}

// The board's video engines sit on its GPUs, which the resident image drives itself.
extern "C" fn pal_h264_encoder_id() -> u32 {
    probe_stack();
    0
}

extern "C" fn pal_h264_encode_dma(_: *const H264EncodeRequest, _: *mut u8, _: usize, _: *mut u32) -> i64 {
    probe_stack();
    -i64::from(ENODEV)
}

static WALL_CLOCK: AtomicWallClock = AtomicWallClock::new_fallback();
// Writer serialization nests the RTC register lock.
static CLOCK_WRITER: RankedKLock<(), { rank::IRQ_DEV + 1 }> = RankedKLock::new(());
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
    // kexec also calls this entry from an already committed kernel stack.
    if !sched::current_ptr().is_null() && sched::with_current_jit(|_| ()).is_some() { probe_stack(); }
    init_wall_clock(crate::boot_info());
    WALL_CLOCK.now_ns(monotonic_ns()) / NS_PER_SEC
}

extern "C" fn wall_clock_ns() -> u64 {
    probe_stack();
    WALL_CLOCK.now_ns(monotonic_ns())
}

extern "C" fn wall_clock_info(out: *mut WallClockInfo) -> i32 {
    probe_stack();
    if out.is_null() || !out.is_aligned() { return -EINVAL; }
    unsafe { write_user(out, &WALL_CLOCK.snapshot(monotonic_ns())) }.err().unwrap_or(0)
}

extern "C" fn wall_clock_adjust(offset: i64, threshold: u64, flags: u32) -> i32 {
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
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
        Err(HalError::NotMapped) => -EFAULT,
        Err(e) => -errno(e),
    }
}

// ---------------------------------------------------------------------------------------------
// Version 8: USB class devices (`makepad_os_usb_class`, driven by the xHCI controller threads)
// ---------------------------------------------------------------------------------------------

// Keep USB registry locks and controller waits disjoint from all caller
// accesses. The C ABI records here contain only integers and explicit padding.
macro_rules! usb_pal_config {
    ($($name:ident: $t:ty => $f:ident;)*) => {$(
        extern "C" fn $name(id: u32, cfg: *const $t) -> i32 {
            probe_stack();
            if cfg.is_null() || !cfg.is_aligned() { return -EINVAL; }
            let Ok(cfg) = (unsafe { read_user(cfg) }) else { return -EFAULT };
            usb::$f::<UsbPlatform>(id, &cfg)
        }
    )*};
}

macro_rules! usb_pal_list {
    ($($name:ident: $t:ty => $f:ident;)*) => {$(
        extern "C" fn $name(out: *mut $t, cap: usize) -> usize {
            probe_stack();
            if cap != 0 && (out.is_null() || !out.is_aligned()) { return 0; }
            let count = usb::$f::<UsbPlatform>(&mut []);
            if cap == 0 || count == 0 { return count; }
            let Ok(mut buf) = staging(count.min(cap)) else { return 0 };
            let n = usb::$f::<UsbPlatform>(&mut buf);
            let used = n.min(buf.len());
            if unsafe { write_users(out, &buf[..used]) }.is_err() { return 0; }
            // A device can be added between the two registry snapshots.
            if used < cap { used } else { n }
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

usb_pal_config! {
    usb_audio_open: UsbAudioStreamCfg => audio_open;
    usb_video_open: UsbVideoStreamCfg => video_open;
    usb_serial_config: UsbSerialConfig => serial_config;
}

// Stream entries accept short transfers. Use one stack page per call so
// neither allocation nor a user fault can interrupt a locked ring operation.
extern "C" fn usb_audio_io(handle: u32, buf: *mut f32, frames: usize, timeout_ns: i64) -> i64 {
    probe_stack();
    let channels = match usb::audio_channels::<UsbPlatform>(handle) {
        Ok(n) => usize::from(n),
        Err(e) => return i64::from(e),
    };
    if frames != 0 && (buf.is_null() || !buf.is_aligned()) { return -i64::from(EINVAL); }
    let mut bits = [0u32; PAGE_SIZE as usize / size_of::<u32>()];
    let take = frames.min(bits.len() / channels);
    let bits = &mut bits[..take * channels];
    let len = core::mem::size_of_val(bits);
    if len != 0 && !uaccess::user_range_ok(buf as usize, len) { return -i64::from(EFAULT); }
    let capture = handle & 1 != 0;
    if !capture {
        // SAFETY: u32 accepts every bit pattern. Never form a reference to caller samples.
        let bytes = unsafe { core::slice::from_raw_parts_mut(bits.as_mut_ptr().cast(), len) };
        if let Err(e) = unsafe { uaccess::try_copy_from_user(bytes, buf as usize) } { return i64::from(e); }
    }
    let n = usb::audio_io::<UsbPlatform>(handle, bits, timeout_ns);
    if n > take as i64 { return -i64::from(EIO); }
    if capture && n > 0 {
        if let Err(e) = unsafe { write_users(buf.cast(), &bits[..n as usize * channels]) } { return i64::from(e); }
    }
    n
}

extern "C" fn usb_midi_recv(out: *mut UsbMidiEvent, cap: usize, timeout_ns: i64) -> i64 {
    probe_stack();
    if cap != 0 && (out.is_null() || !out.is_aligned()) { return -i64::from(EINVAL); }
    let mut buf = [UsbMidiEvent::default(); PAGE_SIZE as usize / size_of::<UsbMidiEvent>()];
    let count = cap.min(buf.len());
    let n = usb::midi_recv::<UsbPlatform>(&mut buf[..count], timeout_ns);
    if n > 0 {
        if let Err(e) = unsafe { write_users(out, &buf[..n as usize]) } { return i64::from(e); }
    }
    n
}

extern "C" fn usb_midi_send(port_id: u32, packets: *const [u8; 4], count: usize) -> i64 {
    probe_stack();
    let mut buf = [[0u8; 4]; PAGE_SIZE as usize / 4];
    let count = count.min(buf.len());
    let packets_buf = &mut buf[..count];
    if let Err(e) = unsafe { uaccess::try_copy_from_user(packets_buf.as_flattened_mut(), packets as usize) } { return i64::from(e); }
    usb::midi_send::<UsbPlatform>(port_id, packets_buf)
}

extern "C" fn usb_video_read_frame(handle: u32, meta: *mut UsbVideoFrameMeta, dst: *mut u8, cap: usize, timeout_ns: i64) -> i64 {
    probe_stack();
    if meta.is_null() || !meta.is_aligned() { return -i64::from(EINVAL); }
    let mut frame = UsbVideoFrameMeta::default();
    let mut data = match user_buffer(dst, cap) { Ok(v) => v, Err(e) => return i64::from(e) };
    let n = usb::video_read_frame::<UsbPlatform>(handle, &mut frame, &mut data, timeout_ns);
    if n >= 0 || n == -i64::from(ENOSPC) {
        if let Err(e) = unsafe { write_user(meta, &frame) } { return i64::from(e); }
    }
    if n > 0 {
        if let Err(e) = unsafe { uaccess::try_copy_to_user(dst as usize, &data[..n as usize]) } { return i64::from(e); }
    }
    n
}

extern "C" fn usb_blk_read(dev_id: u32, start_block: u64, dst: *mut u8, bytes: usize) -> i32 {
    probe_stack();
    let mut data = match user_buffer(dst, bytes) { Ok(v) => v, Err(e) => return e };
    let rc = usb::blk_read::<UsbPlatform>(dev_id, start_block, &mut data);
    if rc != 0 { return rc; }
    unsafe { uaccess::try_copy_to_user(dst as usize, &data) }.err().unwrap_or(0)
}

extern "C" fn usb_blk_write(dev_id: u32, start_block: u64, src: *const u8, bytes: usize, flags: u32) -> i32 {
    probe_stack();
    let data = match user_input(src, bytes) { Ok(v) => v, Err(e) => return e };
    usb::blk_write::<UsbPlatform>(dev_id, start_block, &data, flags)
}

extern "C" fn usb_serial_io(port_id: u32, buf: *mut u8, len: usize, flags: u32, timeout_ns: i64) -> i64 {
    probe_stack();
    if flags & USB_SERIAL_IO_POLL != 0 { return usb::serial_poll::<UsbPlatform>(port_id, timeout_ns); }
    let mut data = [0; PAGE_SIZE as usize];
    let len = len.min(data.len());
    let data = &mut data[..len];
    if flags & USB_SERIAL_IO_WRITE != 0 {
        if let Err(e) = unsafe { uaccess::try_copy_from_user(data, buf as usize) } { return i64::from(e); }
        return usb::serial_write::<UsbPlatform>(port_id, data, timeout_ns);
    }
    let n = usb::serial_read::<UsbPlatform>(port_id, data, timeout_ns);
    if n > 0 {
        if let Err(e) = unsafe { uaccess::try_copy_to_user(buf as usize, &data[..n as usize]) } { return i64::from(e); }
    }
    n
}

extern "C" fn usb_device_xfer(dev_id: u32, req: *mut UsbXferReq) -> i32 {
    probe_stack();
    if req.is_null() || !req.is_aligned() { return -EINVAL; }
    let Ok(mut request) = (unsafe { read_user(req) }) else { return -EFAULT };
    let input = (if request.kind == USB_XFER_CONTROL { request.setup[0] } else { request.endpoint }) & 0x80 != 0;
    let ptr = request.data as *mut u8;
    let len = request.len as usize;
    let data = if input { user_buffer(ptr, len) } else { user_input(ptr, len) };
    request.actual = 0;
    let rc = match data {
        Err(e) => e,
        Ok(mut data) => {
            let rc = usb::device_xfer::<UsbPlatform>(usb::Caller::of(sched::current_tid()), dev_id, &mut request, &mut data);
            if input && rc == 0 {
                unsafe { uaccess::try_copy_to_user(ptr as usize, &data[..request.actual as usize]) }.err().unwrap_or(0)
            } else { rc }
        }
    };
    request.status = rc;
    unsafe { write_user(req, &request) }.err().unwrap_or(rc)
}

extern "C" fn usb_audio_close(handle: u32) -> i32 {
    probe_stack();
    usb::audio_close::<UsbPlatform>(handle)
}

extern "C" fn usb_video_close(handle: u32) -> i32 {
    probe_stack();
    usb::video_close::<UsbPlatform>(handle)
}

extern "C" fn rt_core_ipi_count() -> u64 {
    probe_stack();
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
    probe_stack();
    let Ok(cfg) = (unsafe { read_user(cfg) }) else { return 0 };
    sched::rt::spawn(&cfg, &[sched::rt::RtEntry { entry, arg }], Some(image_rt_tls())).map_or(0, |h| h[0])
}

extern "C" fn pal_rt_thread_spawn_pair(cfg: *const RtThreadConfig, entry0: extern "C" fn(*mut u8), arg0: *mut u8, entry1: extern "C" fn(*mut u8), arg1: *mut u8, out_handles: *mut [u64; 2]) -> i32 {
    probe_stack();
    let Ok(cfg) = (unsafe { read_user(cfg) }) else { return -EFAULT };
    if let Err(e) = probe_output(out_handles.cast(), size_of::<[u64; 2]>()) { return e; }
    let entries = [sched::rt::RtEntry { entry: entry0, arg: arg0 }, sched::rt::RtEntry { entry: entry1, arg: arg1 }];
    match sched::rt::spawn(&cfg, &entries, Some(image_rt_tls())) {
        Ok(handles) => {
            if let Err(e) = unsafe { write_user(out_handles, &handles) } {
                for handle in handles { let _ = sched::rt::stop(handle); }
                for handle in handles { let _ = sched::rt::destroy(handle); }
                return e;
            }
            0
        }
        Err(e) => e.errno(),
    }
}

extern "C" fn pal_rt_thread_stop(handle: u64) -> i32 {
    probe_stack();
    rt_status(sched::rt::stop(handle))
}

extern "C" fn pal_rt_thread_join(handle: u64, timeout_ns: i64) -> i32 {
    probe_stack();
    rt_status(sched::rt::join(handle, timeout_ns))
}

extern "C" fn pal_rt_thread_destroy(handle: u64) -> i32 {
    probe_stack();
    rt_status(sched::rt::destroy(handle))
}

extern "C" fn pal_rt_kick_watchdog() {
    probe_stack();
    sched::rt::kick_watchdog()
}

extern "C" fn pal_cpu_topology(out: *mut CpuTopoEntry, cap: usize) -> usize {
    probe_stack();
    if out.is_null() || cap == 0 { return sched::rt::cpu_topology(&mut []); }
    let mut entries = [CpuTopoEntry::default(); makepad_os_core::slab::MAX_CPUS];
    let total = sched::rt::cpu_topology(&mut entries);
    let used = total.min(cap).min(entries.len());
    unsafe { write_users(out, &entries[..used]) }.map_or(0, |()| total)
}

// ---------------------------------------------------------------------------------------------
// Version 4: PCI Express devices, coherent DMA, device interrupts
// ---------------------------------------------------------------------------------------------

extern "C" fn pal_pci_device_count() -> u32 {
    probe_stack();
    pci::count()
}

extern "C" fn pal_pci_parent_index(index: u32, out_parent: *mut u32) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    if out_parent.is_null() { return -EFAULT; }
    if index >= pci::count() { return -ENODEV; }
    let parent = pci::parent(index).map_or(u32::MAX, |(parent, _)| parent);
    // SAFETY: u32 has no padding and write_user checks the output mapping.
    unsafe { write_user(out_parent, &parent) }.err().unwrap_or(0)
}

extern "C" fn pal_pci_set_power_state(index: u32, d_state: u8) -> i32 {
    if thread_is_rt() != 0 { return -EPERM; }
    status(pci::set_power_state(index, d_state))
}

extern "C" fn pal_pci_device_info(index: u32, out: *mut PciDeviceDesc) -> i32 {
    probe_stack();
    if out.is_null() {
        return -EFAULT;
    }
    match pci::info(index) {
        Ok(desc) => unsafe { write_user(out, &desc) }.err().unwrap_or(0),
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_pci_config_read32(index: u32, offset: u16, out_val: *mut u32) -> i32 {
    probe_stack();
    if out_val.is_null() {
        return -EFAULT;
    }
    match pci::config_read32(index, offset) {
        Ok(v) => unsafe { write_user(out_val, &v) }.err().unwrap_or(0),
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
            if let Err(e) = unsafe { write_user(out_va, &va) } { return e; }
            unsafe { write_user(out_size, &size) }.err().unwrap_or(0)
        }
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_pci_enable_irq(index: u32, entry: u16, out_handle: *mut u32) -> i32 {
    probe_stack();
    if let Err(e) = probe_output(out_handle.cast(), size_of::<u32>()) { return e; }
    match pci::enable_irq(index, entry) {
        Ok(handle) => unsafe { write_user(out_handle, &handle) }.err().unwrap_or(0),
        Err(e) => -errno(e),
    }
}

/// Sleeps until handle `handle`'s interrupt count is no longer `last_seq` and returns it (as a
/// non-negative number), or `-ETIMEDOUT` after `timeout_ns` (0: no wait; negative: no limit),
/// or `-EINTR` when the thread was kicked.
extern "C" fn pal_pci_irq_wait(handle: u32, last_seq: u32, timeout_ns: i64) -> i64 {
    probe_stack();
    let Some(word) = pci::irq_seq_word(handle) else { return -i64::from(EINVAL) };
    wait_event(word, timeout_ns, -i64::from(ETIMEDOUT), |seq| (seq != last_seq).then_some(i64::from(seq)))
}

static PAL_DMA: KMutex<PalAllocations<u64>, { rank::KMUTEX_DMA }> = KMutex::new(PalAllocations::new());

extern "C" fn pal_dma_alloc(bytes: usize, flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32 {
    probe_stack();
    if out_va.is_null() || out_dma.is_null() {
        return -EFAULT;
    }
    if !image_may_take(bytes) || !PAL_DMA.lock().reserve() { return -ENOMEM; }
    let (va, dma) = match mm::dma::alloc(bytes, flags) {
        Ok(pair) => pair,
        Err(e) => {
            PAL_DMA.lock().finish(None);
            return -errno(e);
        }
    };
    // SAFETY: both values are integers. No pool or ownership lock spans a copy.
    let copied = unsafe { write_user(out_dma, &dma).and_then(|()| write_user(out_va, &va)) };
    PAL_DMA.lock().finish(copied.is_ok().then_some(va));
    if let Err(e) = copied {
        let _ = mm::dma::free(va);
        return e;
    }
    0
}

extern "C" fn pal_dma_free(va: u64) -> i32 {
    probe_stack();
    if !PAL_DMA.lock().take(va) { return -ENOENT; }
    status(mm::dma::free(va))
}

extern "C" fn pal_dma_sync(va: u64, len: usize, flags: u32) -> i32 {
    probe_stack();
    status(mm::dma::sync(va, len, flags))
}

// ---------------------------------------------------------------------------------------------
// Version 6: hardware hypervisor & writable store extents (slots 61..=67)
// ---------------------------------------------------------------------------------------------

extern "C" fn pal_vm_create(flags: u32, out_vm_id: *mut u32) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt {
        return -EPERM;
    }
    if out_vm_id.is_null() {
        return -EFAULT;
    }
    match hv_vmm::vm_create(flags) {
        Ok(id) => {
            if let Err(e) = unsafe { write_user(out_vm_id, &id) } {
                let _ = hv_vmm::vm_destroy(id);
                return e;
            }
            0
        }
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_vm_map_mem(vm_id: u32, gpa: u64, len: u64, flags: u32, out_host_va: *mut u64) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt {
        return -EPERM;
    }
    if let Err(e) = probe_output(out_host_va.cast(), size_of::<u64>()) { return e; }
    match hv_vmm::vm_map_mem_pinned(vm_id, gpa, len, flags) {
        Ok((va, _pin)) => unsafe { write_user(out_host_va, &va) }.err().unwrap_or(0),
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_vm_vcpu_ctl(vm_id: u32, vcpu_id: u32, op: u32, arg_ptr: *mut u8, arg_len: usize) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt {
        return -EPERM;
    }
    status(hv_vmm::vm_vcpu_ctl(vm_id, vcpu_id, op, arg_ptr, arg_len))
}

extern "C" fn pal_vm_vcpu_run(vm_id: u32, vcpu_id: u32, run: *mut VcpuRunState) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt {
        return -EPERM;
    }
    if run.is_null() || (run as usize) % core::mem::align_of::<VcpuRunState>() != 0 {
        return -EFAULT;
    }
    let Ok(mut state) = (unsafe { read_user(run) }) else { return -EFAULT };
    let result = hv_vmm::vm_vcpu_run(vm_id, vcpu_id, &mut state);
    if let Err(e) = unsafe { write_user(run, &state) } { return e; }
    status(result)
}

extern "C" fn pal_vm_inject_irq(vm_id: u32, vcpu_id: u32, irq: *const IrqInject) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt {
        return -EPERM;
    }
    let Ok(irq) = (unsafe { read_user(irq) }) else { return -EFAULT };
    status(hv_vmm::vm_inject_irq(vm_id, vcpu_id, irq))
}

extern "C" fn pal_vm_destroy(vm_id: u32) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt {
        return -EPERM;
    }
    status(hv_vmm::vm_destroy(vm_id))
}

// Version 15, slots 109..=113.
extern "C" fn pal_vm_freeze(vm_id: u32, out_template_id: *mut u32) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    // Freeze retains the slot number. Fault in the result before consuming
    // the VM so a bad pointer never releases a still-owned handle for reuse.
    // SAFETY: the checked user copy may fault here, outside all locks.
    if let Err(e) = unsafe { uaccess::try_copy_to_user(out_template_id as usize, &vm_id.to_ne_bytes()) } { return e; }
    match hv_vmm::vm_freeze(vm_id) {
        Ok(_) => 0,
        Err(HalError::AlreadyMapped) => -EBUSY,
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_vm_clone(template_id: u32, out_vm_id: *mut u32) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    if !uaccess::user_range_ok(out_vm_id as usize, size_of::<u32>()) { return -EFAULT; }
    let id = match hv_vmm::vm_clone(template_id) {
        Ok(id) => id,
        Err(e) => return -errno(e),
    };
    // SAFETY: the output is in the caller's address range and no VM lock is held.
    if let Err(e) = unsafe { uaccess::try_copy_to_user(out_vm_id as usize, &id.to_ne_bytes()) } {
        let _ = hv_vmm::vm_destroy(id);
        return e;
    }
    0
}

extern "C" fn pal_vm_template_drop(template_id: u32) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    status(hv_vmm::vm_template_drop(template_id))
}

extern "C" fn pal_vm_mem_read(vm_id: u32, gpa: u64, dst: *mut u8, len: usize) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    if len == 0 { return status(hv_vmm::vm_mem_read(vm_id, gpa, &mut [])); }
    let mut buf = match user_buffer(dst, len) { Ok(b) => b, Err(e) => return e };
    match hv_vmm::vm_mem_read(vm_id, gpa, &mut buf) {
        Ok(()) => unsafe { uaccess::try_copy_to_user(dst as usize, &buf) }.err().unwrap_or(0),
        Err(e) => -errno(e),
    }
}

extern "C" fn pal_vm_mem_write(vm_id: u32, gpa: u64, src: *const u8, len: usize) -> i32 {
    probe_stack();
    if percpu::cpu_local().role() == CoreRole::HardRt { return -EPERM; }
    let buf = match user_input(src, len) { Ok(b) => b, Err(e) => return e };
    status(hv_vmm::vm_mem_write(vm_id, gpa, &buf))
}

/// Writes `len` bytes (4 KiB multiple) starting at store block `start_lba` strictly inside a
/// previously allocated extent, flushing the block device when `flush != 0`.
extern "C" fn pal_store_write_ext(start_lba: u64, src: *const u8, len: usize, flush: u32) -> i32 {
    probe_stack();
    if len % STORE_BLOCK_SIZE != 0 || (len != 0 && src.is_null()) {
        return -EINVAL;
    }
    let data = match user_input(src, len) { Ok(b) => b, Err(e) => return e };
    status(store::with(|s| {
        if !data.is_empty() {
            let mut found = None;
            s.for_each_extent(|e| {
                if start_lba.checked_sub(e.start_block).is_some_and(|off| off < e.block_count) {
                    found = Some(*e);
                }
            })?;
            let e = found.ok_or(HalError::NotFound)?;
            s.write_extent(&e, start_lba - e.start_block, &data)?;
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
    kernel_self_update_kexec: pal_self_update_kexec,
    kernel_self_update_commit: pal_self_update_commit,
    kernel_self_update_status: crate::self_update::kernel_self_update_status,
    thread_set_sched, thread_current_cpu, thread_cpu_ns,
    reboot_mode, boot_notify,
    store_kv_open, store_read_kv_range, vm_map_store_kv, store_kv_close, store_seq, store_source_seq, vm_map_copy, store_put_ident, store_kv_stat,
    vm_freeze: pal_vm_freeze,
    vm_clone: pal_vm_clone,
    vm_template_drop: pal_vm_template_drop,
    vm_mem_read: pal_vm_mem_read,
    vm_mem_write: pal_vm_mem_write,
    sys_telemetry,
    cpu_core_stats,
    thread_list_stats,
    home_block_info, home_block_read, home_block_write, home_block_flush,
    pci_parent_index: pal_pci_parent_index,
    pci_set_power_state: pal_pci_set_power_state,
    dma_sync: pal_dma_sync,
    store_compare_publish,
    store_hold,
    store_release,
    store_list_holds,
    store_collect_delete,
    code_publish_sync,
    code_publish_caps,
    jit_image_sha256: [0; 32],
    store_delete_prefix,
    vm_mincore,
    store_stage_open,
    store_stage_write,
    store_stage_close,
    net_link_mbps: pal_net_link_mbps,
    ota_patch_reply,
    h264_encoder_id: pal_h264_encoder_id,
    h264_encode_dma: pal_h264_encode_dma,
    platform_irq_attach: pal_absent::platform_irq_attach,
    platform_irq_wait: pal_absent::platform_irq_wait,
    platform_irq_ack: pal_absent::platform_irq_ack,
    lease_submit: pal_absent::lease_submit,
    lease_return: pal_absent::lease_return,
    clock_page_info: pal_absent::clock_page_info,
    rt_channel_try_submit: pal_absent::rt_channel_try_submit,
    rt_channel_poll: pal_absent::rt_channel_poll,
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

    /// The shared resident, of a boot whose slot and loader bring none.
    fn from_store() -> Option<Self> {
        PC_RESIDENT_KEYS.into_iter().find_map(Self::from_store_key)
    }

    /// Starts the image this holds, packed or not.
    fn start(self, source: &str, bi: &BootInfo) -> Option<u64> {
        let image = if lz4_boot::is_mkplz4(self.bytes()) {
            let unpacked = Self::decompress_mkplz4(self.bytes(), source);
            self.release();
            unpacked?
        } else {
            self
        };
        let tid = start_image(image.bytes(), source, bi);
        image.release();
        tid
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

/// Loads the resident JIT image and starts its first thread at its entry point with the table.
/// Returns that thread's id. The slot this kernel was booted from comes first: a resident paired
/// with it is the one the update was tried with, and if it is refused nothing else is started.
/// Then the loader's (`BootInfo::initrd_*`), then the store's shared one. A loader's resident
/// installed after the slot was filled comes before the slot's.
///
/// The loader's copy stays where it is: a kexec hands the same `initrd_*` to the next kernel,
/// which starts the image from it again.
pub fn start_jit_host(bi: &BootInfo) -> Option<u64> {
    init_wall_clock(bi);
    match crate::self_update::slot_resident() {
        Ok(Some((pair, key))) => {
            let staged = StagedImage::from_store_key(key)?;
            if let Err(e) = pair.check_image(staged.bytes()) {
                kprintln!("[jit] the resident of slot {} was not started: {:?}", pair.slot, e);
                staged.release();
                return None;
            }
            return staged.start("the active slot", bi);
        }
        Ok(None) => {}
        Err(e) => {
            kprintln!("[jit] the active slot's resident was not started: {:?}", e);
            return None;
        }
    }
    if bi.initrd_phys != 0 && bi.initrd_len != 0 {
        let raw = unsafe { core::slice::from_raw_parts(phys_to_virt(bi.initrd_phys), bi.initrd_len as usize) };
        if lz4_boot::is_mkplz4(raw) {
            return StagedImage::decompress_mkplz4(raw, "the loader")?.start("the loader", bi);
        }
        return start_image(raw, "the loader", bi);
    }
    StagedImage::from_store()?.start("the store", bi)
}

/// Loads the image file `elf` and starts its first thread; nothing of `elf` is referred to
/// once this returns. All storage formats seal the same uncompressed ELF.
fn start_image(elf: &[u8], source: &str, bi: &BootInfo) -> Option<u64> {
    let mut read = |off: usize, out: &mut [u8]| off.checked_add(out.len()).and_then(|end| elf.get(off..end)).map(|b| out.copy_from_slice(b)).is_some();
    if let Err(why) = KernelInterfaces::OWN.admit_image(elf.len(), &mut read) {
        kprintln!("[jit] the JIT image from {} is not for this kernel: {:?}", source, why);
        return None;
    }
    let sha256 = lz4_boot::elf_merkle_sha256(elf);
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
    // A service-only image has no display owner. Keep its logs visible even when
    // maintenance over Ethernet has not come up yet.
    let keep_console = store::with(|store| {
        let mut mode = [0; 6];
        Ok(store.get_kv(b"/boot/display", &mut mode) == Ok(mode.len()) && mode == *b"kernel")
    }).unwrap_or(false);
    if keep_console {
        kprintln!("[jit] kernel console retained for the service image");
    }
    unsafe {
        *IMAGE_TLS.get() = parsed.tls;
        let pal = &mut *KERNEL_PAL.get();
        pal.cpu_count = percpu::cpu_count();
        pal.total_ram_bytes = mm::total_frames() as u64 * PAGE_SIZE;
        pal.jit_eh_frame_hdr_va = parsed.eh_frame_hdr_va;
        pal.jit_eh_frame_hdr_len = parsed.eh_frame_hdr_len;
        pal.jit_image_base = base;
        pal.jit_image_len = end - base;
        if !keep_console && bi.fb.present == 1 && bi.fb.bpp == 32 {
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
        // A loader or previous kexec epoch cannot vouch for this boot's generator.
        pal.boot_flags = bi.boot_flags & !BOOT_FLAG_HW_CSPRNG;
        if HW_CSPRNG_READY.load(Ordering::Acquire) {
            pal.boot_flags |= BOOT_FLAG_HW_CSPRNG;
        }
        pal.boot_epoch = bi.boot_epoch;
        pal.jit_image_sha256 = sha256;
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
