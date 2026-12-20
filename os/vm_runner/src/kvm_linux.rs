//! Linux KVM. Keep the existing monitor's checked ABI definitions in one place.
//! Each worker owns its kvm_run mapping. A kick never borrows the run page.

#[path = "../../kvm_run/src/kvm_abi.rs"]
pub mod abi;

use crate::{devices::DeviceBus, BootState, HostRam, VmBackend};
use abi::*;
use makepad_os_vmm::RamBacking;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::{atomic::{AtomicBool, Ordering}, Mutex};

fn checked(rc: i32, what: &str) -> Result<i32, String> {
    if rc < 0 { Err(format!("{what}: {}", io::Error::last_os_error())) } else { Ok(rc) }
}

// Each invocation supplies the exact Linux UAPI payload for the named ioctl.
// Never pass a reference via varargs, even for an input-only request.
macro_rules! call {
    ($file:expr, $request:ident, $arg:expr) => {{
        let arg = $arg;
        // SAFETY: the File lives across this synchronous ioctl, all pointer
        // arguments point into caller-owned storage of the request's ABI size.
        checked(unsafe { ioctl($file.as_raw_fd(), $request, arg) }, stringify!($request))
    }};
}

fn owned_fd(fd: i32) -> File {
    // SAFETY: only called on a freshly created nonnegative KVM descriptor,
    // with no other owner, and exactly once for each successful creation.
    unsafe { File::from_raw_fd(fd) }
}

extern "C" fn interrupt(_: i32) {}

static SIGNAL: Mutex<(usize, Option<SigAction>)> = Mutex::new((0, None));

struct KickSignal;

impl KickSignal {
    fn acquire() -> Result<Self, String> {
        let mut state = SIGNAL.lock().unwrap();
        if state.0 == 0 {
            let handler = interrupt as extern "C" fn(i32) as usize;
            let act = SigAction { handler, mask: [0; 16], flags: 0, restorer: 0 };
            let mut old = SigAction { handler: 0, mask: [0; 16], flags: 0, restorer: 0 };
            // SAFETY: query only, with a writable libc sigaction output buffer.
            checked(unsafe { sigaction(SIGUSR1, std::ptr::null(), &mut old) }, "query SIGUSR1")?;
            if old.handler > 1 { return Err("SIGUSR1 already has a handler, cannot reserve KVM kick signal".into()); }
            // SAFETY: static signal-safe function without SA_RESTART, input valid for the call.
            checked(unsafe { sigaction(SIGUSR1, &act, std::ptr::null_mut()) }, "install KVM kick")?;
            state.1 = Some(old);
        }
        state.0 += 1;
        Ok(Self)
    }
}

impl Drop for KickSignal {
    fn drop(&mut self) {
        let mut state = SIGNAL.lock().unwrap();
        state.0 -= 1;
        if state.0 == 0 {
            if let Some(old) = state.1.take() {
                // SAFETY: this is the exact action saved above. All vCPUs have exited.
                if unsafe { sigaction(SIGUSR1, &old, std::ptr::null_mut()) } < 0 {
                    eprintln!("restore SIGUSR1: {}", io::Error::last_os_error());
                }
            }
        }
    }
}

struct Vcpu {
    file: File,
    owner: Mutex<Option<u64>>,
}

struct Running<'a> {
    owner: &'a Mutex<Option<u64>>,
    ptr: *mut u8,
    len: usize,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        *self.owner.lock().unwrap() = None;
        // SAFETY: no KVM_RUN is active and this guard owns that entire mapping.
        unsafe { munmap(self.ptr.cast(), self.len) };
    }
}

impl Vcpu {
    fn enter(&self, len: usize) -> Result<Running<'_>, String> {
        extern "C" {
            fn pthread_sigmask(how: i32, set: *const u64, old: *mut u64) -> i32;
        }
        let mut owner = self.owner.lock().unwrap();
        if owner.is_some() { return Err("vCPU already running".into()); }
        let mut signals = [0u64; 16];
        signals[0] = 1 << (SIGUSR1 - 1);
        // SAFETY: SIG_UNBLOCK affects only this dedicated worker. The initialized
        // Linux sigset_t contains only our signal, no old mask is requested.
        let rc = unsafe { pthread_sigmask(1, signals.as_ptr(), std::ptr::null_mut()) };
        if rc != 0 { return Err(format!("unblock KVM kick: {}", io::Error::from_raw_os_error(rc))); }
        // SAFETY: kernel-provided length, offset zero and live vCPU descriptor.
        let page = unsafe { mmap(std::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, self.file.as_raw_fd(), 0) };
        if page == MAP_FAILED { return Err(format!("map kvm_run: {}", io::Error::last_os_error())); }
        // SAFETY: pthread_self is valid until this worker retires the handle under the lock.
        *owner = Some(unsafe { pthread_self() });
        Ok(Running { owner: &self.owner, ptr: page.cast(), len })
    }
}

pub struct Kvm {
    cpus: Vec<Vcpu>,
    #[cfg(target_arch = "aarch64")]
    _gic: File,
    vm: File,
    // Drop descriptors before host backing, including on partial startup.
    slots: Vec<HostRam>,
    run_size: usize,
    stopped: AtomicBool,
    _signal: KickSignal,
}

impl Kvm {
    pub fn new(count: u32) -> Result<Self, String> {
        let kvm = OpenOptions::new().read(true).write(true).open("/dev/kvm").map_err(|e| format!("/dev/kvm: {e}"))?;
        if call!(kvm, KVM_GET_API_VERSION, 0u64)? != KVM_API_VERSION { return Err("KVM API version mismatch".into()); }
        let run_size = call!(kvm, KVM_GET_VCPU_MMAP_SIZE, 0u64)? as usize;
        if run_size < KVM_RUN_UNION_OFFSET + 256 { return Err("short kvm_run mapping".into()); }
        let vm = owned_fd(call!(kvm, KVM_CREATE_VM, 0u64)?);
        #[cfg(target_arch = "x86_64")]
        x86::irqchip(&vm)?;
        let mut cpus = Vec::new();
        for id in 0..count {
            let file = owned_fd(call!(vm, KVM_CREATE_VCPU, u64::from(id))?);
            #[cfg(target_arch = "x86_64")]
            x86::cpuid(&kvm, &file, id, count)?;
            #[cfg(target_arch = "aarch64")]
            arm::init(&vm, &file, id)?;
            cpus.push(Vcpu { file, owner: Mutex::new(None) });
        }
        Ok(Self {
            cpus, run_size,
            #[cfg(target_arch = "aarch64")]
            _gic: arm::gic(&vm)?,
            vm, slots: Vec::new(), stopped: AtomicBool::new(false), _signal: KickSignal::acquire()?,
        })
    }

    fn io(&self, bus: &Mutex<DeviceBus>, run: &Running) -> Result<bool, String> {
        // SAFETY: KVM_EXIT_IO initialized this union member and the mapping
        // contains the full union. Copy the header before using data_offset.
        let io = unsafe { run.ptr.add(KVM_RUN_UNION_OFFSET).cast::<KvmRunIo>().read() };
        let size = io.size as usize;
        let base = io.data_offset as usize;
        let len = io.count as usize * size;
        if !matches!(size, 1 | 2 | 4) || base > run.len || len > run.len - base {
            return Err("invalid KVM port IO range".into());
        }
        for off in (base..base + len).step_by(size) {
            // SAFETY: a single validated element within this worker's run page.
            let data = unsafe { std::slice::from_raw_parts_mut(run.ptr.add(off), size) };
            let write = if io.direction == KVM_EXIT_IO_OUT {
                let mut bytes = [0; 8];
                bytes[..size].copy_from_slice(data);
                Some(u64::from_le_bytes(bytes))
            } else { None };
            match (io.port, write) {
                (0xf4, Some(0x10)) | (0xcf9, Some(6)) => return Ok(true),
                (0xf4, Some(code)) => return Err(format!("guest debug exit {code:#x}")),
                _ => {}
            }
            let value = self.access(bus, u64::from(io.port), size, write)?;
            if write.is_none() { data.copy_from_slice(&value.to_le_bytes()[..size]); }
        }
        Ok(false)
    }

    fn access(&self, bus: &Mutex<DeviceBus>, addr: u64, size: usize, write: Option<u64>) -> Result<u64, String> {
        let mut bus = bus.lock().map_err(|_| "device bus poisoned")?;
        let value = bus.access(addr, size, write)?;
        let pending = bus.take_irqs();
        drop(bus);
        crate::deliver_irqs(self, pending)?;
        Ok(value)
    }
}

impl VmBackend for Kvm {
    fn map_ram(&mut self, gpa: u64, len: usize) -> Result<Box<dyn RamBacking>, String> {
        let ram = HostRam::new(len)?;
        let region = KvmUserspaceMemoryRegion {
            slot: self.slots.len() as u32, flags: 0, guest_phys_addr: gpa,
            memory_size: len as u64, userspace_addr: ram.ptr() as u64,
        };
        call!(self.vm, KVM_SET_USER_MEMORY_REGION, &region as *const KvmUserspaceMemoryRegion)?;
        self.slots.push(ram.clone());
        Ok(Box::new(ram))
    }

    fn create_vcpu(&self, id: u32, boot: BootState) -> Result<(), String> {
        let file = &self.cpus.get(id as usize).ok_or("invalid KVM vCPU")?.file;
        #[cfg(target_arch = "x86_64")]
        return x86::configure(file, id, boot);
        #[cfg(target_arch = "aarch64")]
        return arm::configure(file, id, boot);
    }

    fn run_vcpu(&self, id: u32, bus: &Mutex<DeviceBus>) -> Result<(), String> {
        let cpu = self.cpus.get(id as usize).ok_or("invalid KVM vCPU")?;
        let run = cpu.enter(self.run_size)?;
        while !self.stopped.load(Ordering::Acquire) {
            // SAFETY: live vCPU, only its owning thread enters KVM_RUN and no
            // reference into the mapped exit record survives a reentry.
            if unsafe { ioctl(cpu.file.as_raw_fd(), KVM_RUN, 0u64) } < 0 {
                let e = io::Error::last_os_error();
                if matches!(e.raw_os_error(), Some(EINTR | EAGAIN)) { continue; }
                return Err(format!("KVM_RUN: {e}"));
            }
            // SAFETY: successful run initialized the fixed header.
            match unsafe { (*run.ptr.cast::<KvmRun>()).exit_reason } {
                KVM_EXIT_INTR => {}
                KVM_EXIT_HLT => break,
                KVM_EXIT_IO => if self.io(bus, &run)? { break; },
                KVM_EXIT_MMIO => {
                    // SAFETY: this exit initialized the MMIO union member. Only
                    // this thread touches the record before the next KVM_RUN.
                    let op = unsafe { &mut *run.ptr.add(KVM_RUN_UNION_OFFSET).cast::<KvmRunMmio>() };
                    let write = (op.is_write != 0).then(|| u64::from_le_bytes(op.data));
                    let value = self.access(bus, op.phys_addr, op.len as usize, write)?;
                    if write.is_none() { op.data = value.to_le_bytes(); }
                }
                24 => {
                    // SAFETY: KVM_EXIT_SYSTEM_EVENT initializes the first u32.
                    let event = unsafe { run.ptr.add(KVM_RUN_UNION_OFFSET).cast::<u32>().read() };
                    if matches!(event, 1 | 2) { break; }
                    return Err(format!("KVM system event {event}"));
                }
                KVM_EXIT_SHUTDOWN => return Err("KVM guest shutdown (triple fault)".into()),
                other => return Err(format!("unexpected KVM exit {other} on vCPU {id}")),
            }
        }
        Ok(())
    }

    fn pulse_irq(&self, irq: u32) -> Result<(), String> {
        #[cfg(target_arch = "aarch64")]
        let irq = irq | (1 << 24); // KVM_ARM_IRQ_TYPE_SPI, absolute INTID
        for level in [1, 0] {
            let line = KvmIrqLevel { irq, level };
            call!(self.vm, KVM_IRQ_LINE, &line as *const KvmIrqLevel)?;
        }
        Ok(())
    }

    fn kick_vcpu(&self, id: u32) {
        let Some(cpu) = self.cpus.get(id as usize) else { return };
        let owner = cpu.owner.lock().unwrap();
        if let Some(thread) = *owner {
            // SAFETY: Running cannot retire this pthread while its lock is
            // held. The handler is installed for the VM's whole lifetime.
            let rc = unsafe { pthread_kill(thread, SIGUSR1) };
            if rc != 0 { eprintln!("KVM kick: {}", io::Error::from_raw_os_error(rc)); }
        }
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        for id in 0..self.cpus.len() { self.kick_vcpu(id as u32); }
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::*;

    const KVM_ARM_PREFERRED_TARGET: u64 = 0x8020_aeaf;
    const KVM_ARM_VCPU_INIT: u64 = 0x4020_aeae;
    const KVM_SET_ONE_REG: u64 = 0x4010_aeac;
    const KVM_CREATE_DEVICE: u64 = 0xc00c_aee0;
    const KVM_SET_DEVICE_ATTR: u64 = 0x4018_aee1;
    const ARM64_CORE_U64: u64 = 0x6030_0000_0010_0000;

    pub(super) fn init(vm: &File, cpu: &File, id: u32) -> Result<(), String> {
        // kvm_vcpu_init = target, features[7]. KVM supplies the PSCI
        // implementation and parks secondary CPUs until the guest's CPU_ON.
        let mut init = [0u32; 8];
        call!(vm, KVM_ARM_PREFERRED_TARGET, init.as_mut_ptr())?;
        init[1] |= (1 << 2) | u32::from(id != 0);
        call!(cpu, KVM_ARM_VCPU_INIT, init.as_ptr())?;
        Ok(())
    }

    pub(super) fn gic(vm: &File) -> Result<File, String> {
        let mut device = [7u32, 0, 0]; // VGIC_V3, output descriptor, flags
        call!(vm, KVM_CREATE_DEVICE, device.as_mut_ptr())?;
        let gic = owned_fd(device[1] as i32);
        #[repr(C)]
        struct Attr { flags: u32, group: u32, attr: u64, addr: u64 }
        for (attr, addr) in [(2, crate::GICD), (3, crate::GICR)] {
            let item = Attr { flags: 0, group: 0, attr, addr: &addr as *const u64 as u64 };
            call!(gic, KVM_SET_DEVICE_ATTR, &item as *const Attr)?;
        }
        let init = Attr { flags: 0, group: 4, attr: 0, addr: 0 };
        call!(gic, KVM_SET_DEVICE_ATTR, &init as *const Attr)?;
        Ok(gic)
    }

    pub(super) fn configure(cpu: &File, id: u32, boot: BootState) -> Result<(), String> {
        if id == 0 {
            // Core register offsets in u32 units: X0, PC, PSTATE (EL1h, DAIF masked).
            for (index, value) in [(0, boot.arg), (64, boot.entry), (66, 0x3c5)] {
                let reg = [ARM64_CORE_U64 | index, &value as *const u64 as u64];
                call!(cpu, KVM_SET_ONE_REG, reg.as_ptr())?;
            }
        }
        Ok(())
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) use x86::x86_boot;

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use crate::{image_loader::BootImage, VmRunConfig, FB_WIDTH, FB_HEIGHT, FB_PHYS, FB_BYTES, FB_SLOT};
    use makepad_os_core::{
        abi::*,
        elf::{ParsedElf64, EM_X86_64},
        hal::{PageFlags, PhysAddr, VirtAddr},
        paging::{PageTableMem, X64PageTable, IA32_PAT_MAKEPADOS},
    };
    use makepad_os_vmm::{GuestMemory, guest_mem::{ACPI_RSDP_GPA, IOAPIC_BASE, LAPIC_BASE}};
    use std::time::{SystemTime, UNIX_EPOCH};

    const PAGE: u64 = 4096;
    const HUGE: u64 = 2 << 20;
    const BOOT_GDT: u64 = 0xe1000;
    const BOOT_DATA: u64 = 0x100000;
    const MEM_MAP: u64 = 0x101000;
    const PT_POOL: u64 = 0x104000;
    const BSP_STACK: u64 = 0x180000;
    const PSTORE: u64 = 0x1e0000;
    const USABLE: u64 = 0x200000;

    pub(super) fn irqchip(vm: &File) -> Result<(), String> {
        let identity = 0xfffd_c000u64;
        call!(vm, KVM_SET_IDENTITY_MAP_ADDR, &identity as *const u64)?;
        call!(vm, KVM_SET_TSS_ADDR, 0xfffd_d000u64)?;
        call!(vm, KVM_CREATE_IRQCHIP, 0u64)?;
        let pit = KvmPitConfig { flags: KVM_PIT_SPEAKER_DUMMY, pad: [0; 15] };
        call!(vm, KVM_CREATE_PIT2, &pit as *const KvmPitConfig)?;
        Ok(())
    }

    pub(super) fn cpuid(kvm: &File, cpu: &File, id: u32, count: u32) -> Result<(), String> {
        // kvm_cpuid2 starts with two u32s followed by a variable-length
        // kvm_cpuid_entry2 array. Grow on E2BIG instead of clipping host leaves.
        let mut capacity = 128usize;
        let mut buf;
        loop {
            let words = capacity.checked_mul(10).and_then(|n| n.checked_add(2)).ok_or("CPUID overflow")?;
            buf = vec![0u32; words];
            buf[0] = u32::try_from(capacity).map_err(|e| e.to_string())?;
            // SAFETY: GET_SUPPORTED_CPUID fills at most capacity entries in
            // this initialized, u32-aligned buffer of 8 + capacity * 40 bytes.
            if unsafe { ioctl(kvm.as_raw_fd(), KVM_GET_SUPPORTED_CPUID, buf.as_mut_ptr()) } >= 0 { break; }
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(E2BIG) { return Err(format!("KVM_GET_SUPPORTED_CPUID: {err}")); }
            capacity *= 2;
        }
        let n = buf[0] as usize;
        if n > capacity { return Err("invalid KVM CPUID length".into()); }
        buf.truncate(2 + n * 10);
        let mut power = false;
        for leaf in buf[2..].chunks_exact_mut(10) {
            match leaf[0] {
                1 => {
                    leaf[4] = (leaf[4] & 255) | 8 << 8 | count << 16 | id << 24;
                    leaf[5] |= (1 << 21) | (1 << 31);
                    leaf[6] |= (1 << 9) | (1 << 16) | (u32::from(count > 1) << 28);
                }
                0xb | 0x1f => leaf[6] = id,
                0x8000_0000 => leaf[3] = leaf[3].max(0x8000_0007),
                0x8000_0001 => leaf[6] |= (1 << 20) | (1 << 29),
                0x8000_0007 => {
                    leaf[6] |= 1 << 8;
                    power = true;
                }
                _ => {}
            }
        }
        if !power {
            buf.extend_from_slice(&[0x8000_0007, 0, 0, 0, 0, 0, 1 << 8, 0, 0, 0]);
            buf[0] += 1;
        }
        call!(cpu, KVM_SET_CPUID2, buf.as_ptr())?;
        Ok(())
    }

    pub(super) fn configure(cpu: &File, id: u32, boot: BootState) -> Result<(), String> {
        if id != 0 {
            let state = KvmMpState { mp_state: KVM_MP_STATE_UNINITIALIZED };
            call!(cpu, KVM_SET_MP_STATE, &state as *const KvmMpState)?;
            return Ok(());
        }
        let mut s = KvmSregs::default();
        call!(cpu, KVM_GET_SREGS, &mut s as *mut KvmSregs)?;
        let data = KvmSegment {
            limit: u32::MAX, selector: 0x10, type_: 3, present: 1, db: 1, s: 1, g: 1, ..Default::default()
        };
        s.cs = KvmSegment { selector: 8, type_: 11, db: 0, l: 1, ..data };
        (s.ds, s.es, s.fs, s.gs, s.ss) = (data, data, data, data, data);
        s.tr = KvmSegment { limit: 0x67, selector: 0x18, type_: 11, present: 1, ..Default::default() };
        s.ldt = KvmSegment { unusable: 1, ..Default::default() };
        s.gdt = KvmDtable { base: BOOT_GDT, limit: 0x27, _padding: [0; 3] };
        s.cr3 = boot.cr3;
        s.cr4 = 0xa0;
        s.efer = 0xd00;
        s.cr0 = 0x8001_0033;
        call!(cpu, KVM_SET_SREGS, &s as *const KvmSregs)?;
        let pat = KvmMsrEntry { index: 0x277, _reserved: 0, data: IA32_PAT_MAKEPADOS };
        let msrs = KvmMsrsBuf { nmsrs: 1, _pad: 0, entries: [pat] };
        if call!(cpu, KVM_SET_MSRS, &msrs as *const KvmMsrsBuf<1>)? != 1 {
            return Err("KVM rejected IA32_PAT".into());
        }
        let regs = KvmRegs { rip: boot.entry, rsp: boot.stack, rdi: boot.arg, rflags: 2, ..Default::default() };
        call!(cpu, KVM_SET_REGS, &regs as *const KvmRegs)?;
        Ok(())
    }

    struct Tables(Vec<[u64; 512]>);

    impl PageTableMem for Tables {
        fn alloc_zeroed_pt_frame(&mut self) -> Option<PhysAddr> {
            let pa = PT_POOL + self.0.len() as u64 * PAGE;
            if pa >= BSP_STACK { return None; }
            self.0.push([0; 512]);
            Some(PhysAddr(pa))
        }
        fn free_pt_frame(&mut self, _: PhysAddr) {}
        unsafe fn table_mut(&mut self, pa: PhysAddr) -> &mut [u64; 512] {
            &mut self.0[((pa.0 - PT_POOL) / PAGE) as usize]
        }
        unsafe fn table_ref(&self, pa: PhysAddr) -> &[u64; 512] {
            &self.0[((pa.0 - PT_POOL) / PAGE) as usize]
        }
    }

    fn put(mem: &mut GuestMemory, addr: u64, bytes: &[u8]) -> Result<(), String> {
        mem.write_bytes(addr, bytes).map_err(|e| format!("x86 boot layout: {e:?}"))
    }

    fn checksum(data: &mut [u8], at: usize) {
        data[at] = data.iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));
    }

    fn acpi(mem: &mut GuestMemory, cpus: u32) -> Result<(), String> {
        let xsdt = ACPI_RSDP_GPA + 0x100;
        let madt = ACPI_RSDP_GPA + 0x200;
        let mut rsdp = [0u8; 36];
        rsdp[..8].copy_from_slice(b"RSD PTR ");
        rsdp[9..15].copy_from_slice(b"MKPDOS");
        rsdp[15] = 2;
        rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
        rsdp[24..32].copy_from_slice(&xsdt.to_le_bytes());
        checksum(&mut rsdp[..20], 8);
        checksum(&mut rsdp, 32);
        put(mem, ACPI_RSDP_GPA, &rsdp)?;
        let mut table = |addr, tag: &[u8], revision, payload: &[u8]| {
            let mut sdt = vec![0; 36];
            sdt[..4].copy_from_slice(tag);
            sdt[4..8].copy_from_slice(&(36 + payload.len() as u32).to_le_bytes());
            sdt[8] = revision;
            sdt[10..24].copy_from_slice(b"MKPDOSMKPADKVM");
            sdt[28..32].copy_from_slice(&ACPI_CREATOR_ID);
            sdt.extend_from_slice(payload);
            checksum(&mut sdt, 9);
            put(mem, addr, &sdt)
        };
        table(xsdt, b"XSDT", 1, &madt.to_le_bytes())?;
        let mut body = (LAPIC_BASE as u32).to_le_bytes().to_vec();
        body.extend_from_slice(&1u32.to_le_bytes());
        for id in 0..cpus as u8 { body.extend_from_slice(&[0, 8, id, id, 1, 0, 0, 0]); }
        body.extend_from_slice(&[1, 12, 0, 0]);
        body.extend_from_slice(&(IOAPIC_BASE as u32).to_le_bytes());
        body.extend_from_slice(&[0; 4]);
        body.extend_from_slice(&[2, 10, 0, 0, 2, 0, 0, 0, 0, 0]);
        table(madt, b"APIC", 3, &body)
    }

    pub(crate) fn x86_boot(mem: &mut GuestMemory, image: &BootImage, cfg: &VmRunConfig, len: usize) -> Result<BootState, String> {
        let elf = ParsedElf64::parse(&image.kernel, EM_X86_64).map_err(|e| format!("kernel ELF: {e:?}"))?;
        if elf.segment_count > MAX_BOOT_RESERVED || len as u64 <= USABLE {
            return Err("kernel exceeds boot layout".into());
        }
        let mut bi = BootInfo::zeroed();
        bi.magic = BOOT_INFO_MAGIC;
        bi.version = BOOT_INFO_VERSION;
        bi.arch = BootArch::X86_64 as u32;
        bi.page_size = PAGE as u32;
        bi.boot_info_phys = BOOT_DATA;
        bi.boot_flags = BOOT_FLAG_KVM;
        use makepad_os_core::mkpos_img::Slot;
        bi.boot_slot = u32::from(match image.slot { Slot::A => SLOT_A, Slot::B => SLOT_B });
        bi.boot_wall_secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        bi.hhdm_offset = VA_HHDM_BASE;
        bi.pml4_phys = PT_POOL;
        bi.acpi_rsdp_phys = ACPI_RSDP_GPA;
        bi.pstore_phys = PSTORE;
        bi.pstore_len = PSTORE_LEN;
        bi.fb = FramebufferInfo {
            present: 1, format: PixelFormat::Bgrx8888 as u32, phys_base: FB_PHYS,
            size: FB_BYTES as u64, width: FB_WIDTH, height: FB_HEIGHT, stride_pixels: FB_WIDTH, bpp: 32,
        };
        let devices = [
            (VIRTIO_MMIO_BLK_PHYS, VIRTIO_BLK_GSI, VIRTIO_ID_BLK),
            (VIRTIO_MMIO_NET_PHYS, VIRTIO_NET_GSI, VIRTIO_ID_NET),
            (VIRTIO_MMIO_INPUT_PHYS, VIRTIO_INPUT_GSI, VIRTIO_ID_INPUT),
        ];
        for (slot, (phys_base, gsi, device_id)) in bi.virtio_mmio.iter_mut().zip(devices.into_iter().skip(usize::from(image.disk.is_none()))) {
            *slot = VirtioMmioDesc { phys_base, gsi, device_id };
        }
        acpi(mem, cfg.cpus)?;
        let gdt = [0u64, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff, 0x0000_8b00_0000_0067, 0];
        for (i, entry) in gdt.iter().enumerate() { put(mem, BOOT_GDT + i as u64 * 8, &entry.to_le_bytes())?; }

        let mut tables = Tables(vec![[0; 512]]);
        let mut pt = X64PageTable::from_pml4(PhysAddr(PT_POOL));
        let mut map = |va, pa, size: u64, step: u64, flags| {
            for off in (0..size).step_by(step as usize) {
                // SAFETY: private boot tables, no vCPU running, table frames
                // come exclusively from the checked PT_POOL below the BSP stack.
                unsafe { pt.map_page(&mut tables, VirtAddr(va + off), PhysAddr(pa + off), flags) }
                    .map_err(|e| format!("boot mapping at {va:#x}: {e:?}"))?;
            }
            Ok::<_, String>(())
        };
        let rw = PageFlags::READ.union(PageFlags::WRITE);
        map(0, 0, 1 << 32, HUGE, PageFlags::READ.union(PageFlags::EXEC).union(PageFlags::HUGE_2M))?;
        map(VA_HHDM_BASE, 0, 1 << 32, HUGE, rw.union(PageFlags::HUGE_2M))?;
        map(VA_BSP_STACK_TOP - BSP_STACK_SIZE, BSP_STACK, BSP_STACK_SIZE, PAGE, rw)?;
        map(VA_WC_BASE, FB_PHYS, bi.fb.size, PAGE, rw.union(PageFlags::CACHE_WC))?;
        bi.kernel_phys_base = USABLE;
        bi.kernel_virt_base = VA_KERNEL_BASE;
        let mut next = USABLE;
        for (span, seg) in bi.boot_reserved.iter_mut().zip(elf.segments()) {
            let bytes = seg.page_count(PAGE).map_err(|e| format!("{e:?}"))? as u64 * PAGE;
            if next + bytes > len as u64 { return Err("kernel segment exceeds RAM".into()); }
            let flags = seg.page_flags().map_err(|e| format!("{e:?}"))?;
            map(seg.aligned_vaddr(PAGE), next, bytes, PAGE, flags)?;
            put(mem, next + seg.vaddr % PAGE, &image.kernel[seg.offset as usize..][..seg.filesz as usize])?;
            *span = PhysSpan::new(next, bytes);
            next += bytes;
        }
        for (i, table) in tables.0.iter().enumerate() {
            // SAFETY: a fully initialized u64 array contains no padding and is
            // immutable during this copy. The x86 host and guest are little-endian.
            let page = unsafe { std::slice::from_raw_parts(table.as_ptr().cast(), PAGE as usize) };
            put(mem, PT_POOL + i as u64 * PAGE, page)?;
        }
        bi.kernel_phys_end = next;
        bi.kernel_elf_phys = next;
        bi.kernel_elf_len = image.kernel.len() as u64;
        put(mem, next, &image.kernel)?;
        if !image.jit.is_empty() {
            bi.initrd_phys = (next + bi.kernel_elf_len).next_multiple_of(PAGE);
            bi.initrd_len = image.jit.len() as u64;
            if bi.initrd_phys + bi.initrd_len > len as u64 { return Err("initrd exceeds guest RAM".into()); }
            put(mem, bi.initrd_phys, &image.jit)?;
        }
        if !image.bootargs.is_empty() || image.app.is_some() || cfg.app_override.is_some() {
            let dtb = image.device_tree(cfg, len, bi.initrd_phys)?;
            bi.dtb_phys = BSP_STACK + BSP_STACK_SIZE;
            bi.dtb_len = dtb.len() as u64;
            if bi.dtb_phys + bi.dtb_len > PSTORE { return Err("bootargs exceed BootData".into()); }
            put(mem, bi.dtb_phys, &dtb)?;
        }
        use PhysMemKind::*;
        let regions = [
            PhysMemRegion::new(0, ACPI_RSDP_GPA, Reserved),
            PhysMemRegion::new(ACPI_RSDP_GPA, PAGE, AcpiReclaimable),
            PhysMemRegion::new(BOOT_GDT, PAGE, BootloaderReclaimable),
            PhysMemRegion::new(BOOT_GDT + PAGE, BOOT_DATA - BOOT_GDT - PAGE, Reserved),
            PhysMemRegion::new(BOOT_DATA, USABLE - BOOT_DATA, BootData),
            PhysMemRegion::new(USABLE, len as u64 - USABLE, Usable),
            PhysMemRegion::new(VIRTIO_MMIO_BLK_PHYS, 7 * VIRTIO_MMIO_SLOT_LEN, Mmio),
            PhysMemRegion::new(FB_PHYS, FB_SLOT as u64, Framebuffer),
            PhysMemRegion::new(IOAPIC_BASE, PAGE, Mmio),
            PhysMemRegion::new(LAPIC_BASE, PAGE, Mmio),
        ];
        bi.mem_map_phys = MEM_MAP;
        bi.mem_map_len = regions.len() as u32;
        // SAFETY: both ABI types are repr(C) with explicit initialized padding.
        // The byte views live only through put and never alias guest memory.
        unsafe {
            put(mem, MEM_MAP, std::slice::from_raw_parts(regions.as_ptr().cast(), std::mem::size_of_val(&regions)))?;
            put(mem, BOOT_DATA, std::slice::from_raw_parts(std::ptr::from_ref(&bi).cast(), size_of::<BootInfo>()))?;
        }
        Ok(BootState { entry: elf.entry_va, cr3: PT_POOL, arg: VA_HHDM_BASE + BOOT_DATA, stack: VA_BSP_STACK_TOP - 8 })
    }
}
