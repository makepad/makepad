//! The slice of Linux's KVM ABI (x86_64) this monitor uses: libc entry points, ioctl numbers
//! and `#[repr(C)]` structs, each with its size checked at compile time against
//! `uapi/linux/kvm.h`.

use core::ffi::c_void;

extern "C" {
    pub fn ioctl(fd: i32, request: u64, ...) -> i32;
    pub fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut c_void;
    pub fn munmap(addr: *mut c_void, len: usize) -> i32;
    pub fn pthread_self() -> u64;
    pub fn pthread_kill(thread: u64, sig: i32) -> i32;
    pub fn sigaction(sig: i32, act: *const SigAction, old: *mut SigAction) -> i32;
}

pub const PROT_READ: i32 = 0x1;
pub const PROT_WRITE: i32 = 0x2;
pub const MAP_SHARED: i32 = 0x01;
pub const MAP_PRIVATE: i32 = 0x02;
pub const MAP_ANON: i32 = 0x20;
pub const MAP_FAILED: *mut c_void = !0usize as *mut c_void;
pub const SIGUSR1: i32 = 10;
pub const EINTR: i32 = 4;
pub const EAGAIN: i32 = 11;
pub const E2BIG: i32 = 7;

/// glibc's `struct sigaction` on x86_64 Linux.
#[repr(C)]
pub struct SigAction {
    pub handler: usize,
    pub mask: [u64; 16],
    pub flags: i32,
    pub restorer: usize,
}
const _: () = assert!(core::mem::size_of::<SigAction>() == 152);

pub const KVM_API_VERSION: i32 = 12;
pub const KVM_GET_API_VERSION: u64 = 0x0000_AE00;
pub const KVM_CREATE_VM: u64 = 0x0000_AE01;
pub const KVM_GET_VCPU_MMAP_SIZE: u64 = 0x0000_AE04;
pub const KVM_GET_SUPPORTED_CPUID: u64 = 0xC008_AE05; // _IOWR(0xAE, 0x05, 8)
pub const KVM_CREATE_VCPU: u64 = 0x0000_AE41;
pub const KVM_SET_USER_MEMORY_REGION: u64 = 0x4020_AE46; // _IOW(0xAE, 0x46, 32)
pub const KVM_SET_TSS_ADDR: u64 = 0x0000_AE47;
pub const KVM_SET_IDENTITY_MAP_ADDR: u64 = 0x4008_AE48; // _IOW(0xAE, 0x48, 8)
pub const KVM_CREATE_IRQCHIP: u64 = 0x0000_AE60;
pub const KVM_IRQ_LINE: u64 = 0x4008_AE61; // _IOW(0xAE, 0x61, 8)
pub const KVM_CREATE_PIT2: u64 = 0x4040_AE77; // _IOW(0xAE, 0x77, 64)
pub const KVM_RUN: u64 = 0x0000_AE80;
pub const KVM_GET_REGS: u64 = 0x8090_AE81; // _IOR(0xAE, 0x81, 144)
pub const KVM_SET_REGS: u64 = 0x4090_AE82; // _IOW(0xAE, 0x82, 144)
pub const KVM_GET_SREGS: u64 = 0x8138_AE83; // _IOR(0xAE, 0x83, 312)
pub const KVM_SET_SREGS: u64 = 0x4138_AE84; // _IOW(0xAE, 0x84, 312)
pub const KVM_SET_MSRS: u64 = 0x4008_AE89; // _IOW(0xAE, 0x89, 8)
pub const KVM_SET_CPUID2: u64 = 0x4008_AE90; // _IOW(0xAE, 0x90, 8)
pub const KVM_SET_MP_STATE: u64 = 0x4004_AE99; // _IOW(0xAE, 0x99, 4)

pub const KVM_PIT_SPEAKER_DUMMY: u32 = 1 << 0; // makes port 0x61 work, which PIT channel 2 timing reads
pub const KVM_MP_STATE_UNINITIALIZED: u32 = 1;

pub const KVM_EXIT_IO: u32 = 2;
pub const KVM_EXIT_HLT: u32 = 5;
pub const KVM_EXIT_MMIO: u32 = 6;
pub const KVM_EXIT_SHUTDOWN: u32 = 8;
pub const KVM_EXIT_FAIL_ENTRY: u32 = 9;
pub const KVM_EXIT_INTR: u32 = 10;
pub const KVM_EXIT_INTERNAL_ERROR: u32 = 17;
pub const KVM_EXIT_IO_IN: u8 = 0;
pub const KVM_EXIT_IO_OUT: u8 = 1;

#[repr(C)]
pub struct KvmUserspaceMemoryRegion {
    pub slot: u32,
    pub flags: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub userspace_addr: u64,
}
const _: () = assert!(core::mem::size_of::<KvmUserspaceMemoryRegion>() == 32);

/// One level change on an interrupt line of the in-kernel interrupt controllers.
#[repr(C)]
pub struct KvmIrqLevel {
    pub irq: u32, // the line (GSI)
    pub level: u32,
}
const _: () = assert!(core::mem::size_of::<KvmIrqLevel>() == 8);

/// Injects one message-signalled interrupt into the in-kernel irqchip (`KVM_CAP_SIGNAL_MSI`).
pub const KVM_SIGNAL_MSI: u64 = 0x4020_AEA5; // _IOW(0xAE, 0xA5, 32)

/// `struct kvm_msi`.
#[repr(C)]
pub struct KvmMsi {
    pub address_lo: u32,
    pub address_hi: u32,
    pub data: u32,
    pub flags: u32,
    pub devid: u32,
    pub pad: [u8; 12],
}
const _: () = assert!(core::mem::size_of::<KvmMsi>() == 32);

#[repr(C)]
pub struct KvmPitConfig {
    pub flags: u32,
    pub pad: [u32; 15],
}
const _: () = assert!(core::mem::size_of::<KvmPitConfig>() == 64);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KvmCpuidEntry2 {
    pub function: u32,
    pub index: u32,
    pub flags: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
    pub _padding: [u32; 3],
}
const _: () = assert!(core::mem::size_of::<KvmCpuidEntry2>() == 40);

#[repr(C)]
pub struct KvmCpuid2Buf<const N: usize = 128> {
    pub nent: u32,
    pub _padding: u32,
    pub entries: [KvmCpuidEntry2; N],
}
const _: () = assert!(core::mem::size_of::<KvmCpuid2Buf<128>>() == 8 + 40 * 128);

impl<const N: usize> KvmCpuid2Buf<N> {
    pub fn boxed() -> Box<Self> {
        Box::new(Self { nent: N as u32, _padding: 0, entries: [KvmCpuidEntry2::default(); N] })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KvmRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}
const _: () = assert!(core::mem::size_of::<KvmRegs>() == 144);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KvmSegment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    pub type_: u8,
    pub present: u8,
    pub dpl: u8,
    pub db: u8,
    pub s: u8,
    pub l: u8,
    pub g: u8,
    pub avl: u8,
    pub unusable: u8,
    pub _padding: u8,
}
const _: () = assert!(core::mem::size_of::<KvmSegment>() == 24);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KvmDtable {
    pub base: u64,
    pub limit: u16,
    pub _padding: [u16; 3],
}
const _: () = assert!(core::mem::size_of::<KvmDtable>() == 16);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KvmSregs {
    pub cs: KvmSegment,
    pub ds: KvmSegment,
    pub es: KvmSegment,
    pub fs: KvmSegment,
    pub gs: KvmSegment,
    pub ss: KvmSegment,
    pub tr: KvmSegment,
    pub ldt: KvmSegment,
    pub gdt: KvmDtable,
    pub idt: KvmDtable,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub apic_base: u64,
    pub interrupt_bitmap: [u64; 4],
}
const _: () = assert!(core::mem::size_of::<KvmSregs>() == 312);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KvmMsrEntry {
    pub index: u32,
    pub _reserved: u32,
    pub data: u64,
}

#[repr(C)]
pub struct KvmMsrsBuf<const N: usize = 4> {
    pub nmsrs: u32,
    pub _pad: u32,
    pub entries: [KvmMsrEntry; N],
}
const _: () = assert!(core::mem::size_of::<KvmMsrsBuf<4>>() == 8 + 16 * 4);

#[repr(C)]
pub struct KvmMpState {
    pub mp_state: u32,
}

/// The fixed head of the shared `kvm_run` page; the exit-specific union starts at offset 32.
#[repr(C)]
pub struct KvmRun {
    pub _request_interrupt_window: u8,
    pub immediate_exit: u8,
    pub _pad1: [u8; 6],
    pub exit_reason: u32,
    pub _ready_for_interrupt_injection: u8,
    pub _if_flag: u8,
    pub _flags: u16,
    pub _cr8: u64,
    pub _apic_base: u64,
}
const _: () = assert!(core::mem::size_of::<KvmRun>() == 32);
pub const KVM_RUN_UNION_OFFSET: usize = 32;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRunIo {
    pub direction: u8,
    pub size: u8,
    pub port: u16,
    pub count: u32,
    pub data_offset: u64,
}

/// `KVM_EXIT_MMIO`: the guest touched an address no memory slot backs. For a read, the
/// monitor fills `data` before the next `KVM_RUN`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRunMmio {
    pub phys_addr: u64,
    pub data: [u8; 8],
    pub len: u32,
    pub is_write: u8,
}
const _: () = assert!(core::mem::size_of::<KvmRunMmio>() == 24 && core::mem::offset_of!(KvmRunMmio, is_write) == 20);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRunFailEntry {
    pub reason: u64,
    pub cpu: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRunInternal {
    pub suberror: u32,
    pub ndata: u32,
    pub data: [u64; 16],
}
