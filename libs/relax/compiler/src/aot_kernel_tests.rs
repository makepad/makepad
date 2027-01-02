//! Compile target Rust source all the way through the linker, without executing foreign code.
use crate::aot_kernel::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

#[path = "../../../../os/core/src/kernel_verify.rs"]
mod kernel_verify;

struct Fixture(PathBuf);

impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("relax-aot-kernel-{}-{id}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("main.rs");
        std::fs::write(&file, source).unwrap();
        Self(file)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_dir(self.0.parent().unwrap());
    }
}

fn spec(arch: KernelArch, path: &Path) -> KernelBuildSpec {
    KernelBuildSpec {
        arch,
        format: KernelFormat::Elf64,
        link_base: if arch == KernelArch::Aarch64 { 0xffff_8000_4020_0000 } else { 0xffff_ffff_8000_0000 },
        entry_symbol: "_start".into(),
        root_crate_name: "kernel".into(),
        root_path: path.to_str().unwrap().into(),
        edition: 2021,
        features: vec![],
        extra_cfgs: vec![],
        deps: vec![],
        core_root: Some(concat!(env!("CARGO_MANIFEST_DIR"), "/std/core/lib.rs").into()),
        alloc_root: None,
        linker_symbols: BTreeMap::new(),
    }
}

fn u16_at(b: &[u8], at: usize) -> u16 { u16::from_le_bytes(b[at..at + 2].try_into().unwrap()) }
fn u32_at(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }
fn u64_at(b: &[u8], at: usize) -> u64 { u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) }

fn check_elf(a: &KernelArtifact, machine: u16) {
    let b = &a.bytes;
    assert_eq!(&b[..7], b"\x7fELF\x02\x01\x01");
    assert_eq!(u16_at(b, 16), 2, "ET_EXEC");
    assert_eq!(u16_at(b, 18), machine);
    assert_eq!(u64_at(b, 24), a.entry_va);
    assert_eq!(a.entry_va, a.link_base);
    assert_eq!(a.sha256, relax_base::sha256::sha256(b));
    let ph = u64_at(b, 32) as usize;
    let stride = u16_at(b, 54) as usize;
    assert_eq!(stride, 56);
    assert_eq!(u16_at(b, 56), 3);
    let mut previous_end = a.link_base;
    for (i, flags) in [5, 4, 6].into_iter().enumerate() {
        let p = ph + i * stride;
        assert_eq!(u32_at(b, p), 1, "PT_LOAD");
        assert_eq!(u32_at(b, p + 4), flags);
        let (off, va) = (u64_at(b, p + 8), u64_at(b, p + 16));
        let (filesz, memsz, align) = (u64_at(b, p + 32), u64_at(b, p + 40), u64_at(b, p + 48));
        assert!(align.is_power_of_two() && align >= 4096);
        assert_eq!(off % align, va % align);
        assert!(va >= previous_end && filesz <= memsz && off + filesz <= b.len() as u64);
        previous_end = va + memsz;
        if flags == 6 { assert!(memsz > filesz, "BSS must be zero-filled by the loader"); }
    }
    let bottom = a.symbols["stack_bottom"];
    let top = a.symbols["stack_top"];
    assert_eq!(top - bottom, 4096);
    assert_eq!(top % 16, 0, "stack alignment before the first C call");
    assert!(bottom >= a.symbols["__bss_start"] && top <= a.symbols["__bss_end"]);
    assert!(a.functions_compiled_o3 > 0 && a.asm_blocks_assembled > 0);
}

const ARM64_SOURCE: &str = r##"
#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .section .head.text, "ax"
    .global _start
_start:
    b boot
    .long 0
    .quad 0
    .quad 0
    .quad 0
    .zero 24
    .long 0x644d5241
    .long 0

    .section .text.vectors, "ax"
    .balign 2048
    .global vectors
vectors:
    ret

    .text
    .global boot
boot:
    adrp x9, descriptor
    ldr x3, [x9, :lo12:descriptor]
    add x1, x9, :lo12:scratch
    adrp x2, COUNTER
    add x2, x2, :lo12:COUNTER
    adrp x9, stack_top
    add x9, x9, :lo12:stack_top
    mov sp, x9
    bl rust_entry
.Lpark:
    wfe
    b .Lpark
    .bss
    .balign 16
    .global stack_bottom, stack_top
stack_bottom:
    .zero 4096
stack_top:
    .data
    .quad 0
    .global descriptor
descriptor:
    .quad 7
    .global scratch
scratch:
    .quad 0
    .rodata
    .global entry_pointer
entry_pointer:
    .quad rust_entry
"#);

#[no_mangle]
pub static mut COUNTER: u64 = 0;

#[no_mangle]
pub unsafe extern "C" fn rust_entry(dtb: u64, scratch: *mut u64, counter: *mut u64, seed: u64) -> u64 {
    let ticks: u64;
    core::arch::asm!("mrs {}, cntvct_el0", out(reg) ticks, options(nomem, nostack));
    let mut value = core::ptr::read_volatile(scratch) ^ dtb ^ seed;
    let mut i = 0u64;
    while i < 3 {
        value = value.rotate_left(5) ^ ticks;
        i = i.wrapping_add(1);
    }
    core::ptr::write_volatile(counter, value);
    core::ptr::write_volatile(scratch, value);
    value
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;

#[test]
fn aot_arm64_minimal_kernel_emits_valid_linux_image_and_elf64() {
    let fixture = Fixture::new(ARM64_SOURCE);
    let mut s = spec(KernelArch::Aarch64, &fixture.0);
    let session = Arc::new(crate::Session::default());
    s.format = KernelFormat::Arm64LinuxImage;
    let image = compile_kernel_o3(&session, &s).unwrap();
    let b = &image.bytes;
    let at = |name: &str| (image.symbols[name] - s.link_base) as usize;
    assert_eq!(image.entry_va, s.link_base);
    assert_eq!(&b[56..60], b"ARM\x64");
    assert_eq!(u64_at(b, 8), 0);
    assert_eq!(u64_at(b, 16), image.image_size);
    assert_eq!(image.image_size, image.symbols["__kernel_end"] - s.link_base);
    assert!(image.image_size > b.len() as u64, "BSS is reserved in RAM only");
    assert_eq!(image.symbols["vectors"] % 2048, 0);
    let branch = u32_at(b, 0);
    assert_eq!(branch >> 26, 0b000101);
    assert_eq!(((branch & 0x03ff_ffff) << 2) as usize, at("boot"));
    let boot = at("boot");
    let adrp_page = |at: usize| {
        let adrp = u32_at(b, at);
        assert_eq!(adrp & 0x9f00_0000, 0x9000_0000);
        let immediate = ((adrp >> 29) & 3) | (((adrp >> 5) & 0x7ffff) << 2);
        let delta = ((immediate as i32) << 11 >> 11) as i64 * 4096;
        ((s.link_base + at as u64) & !4095).checked_add_signed(delta).unwrap()
    };
    let page = adrp_page(boot);
    let load_offset = u64::from((u32_at(b, boot + 4) >> 10) & 4095) * 8;
    let add_offset = u64::from((u32_at(b, boot + 8) >> 10) & 4095);
    assert_eq!(page + load_offset, image.symbols["descriptor"]);
    assert_eq!(page + add_offset, image.symbols["scratch"]);
    assert_eq!(u64_at(b, at("descriptor")), 7);
    assert_eq!(u64_at(b, at("scratch")), 0);
    for (insn, symbol) in [(12, "COUNTER"), (20, "stack_top")] {
        let lo = u64::from((u32_at(b, boot + insn + 4) >> 10) & 4095);
        assert_eq!(adrp_page(boot + insn) + lo, image.symbols[symbol]);
    }
    assert_eq!(u32_at(b, boot + 28), 0x9100_013f, "mov sp, x9");
    let call = u32_at(b, boot + 32);
    assert_eq!(call >> 26, 0b100101);
    let delta = i64::from((call << 6) as i32 >> 4);
    assert_eq!((image.symbols["boot"] + 32).checked_add_signed(delta), Some(image.symbols["rust_entry"]));
    assert_eq!(u32_at(b, boot + 36), 0xd503_205f, "wfe");
    assert_eq!(u32_at(b, boot + 40), 0x17ff_ffff, "branch back to wfe");
    assert_eq!(u64_at(b, at("entry_pointer")), image.symbols["rust_entry"]);
    assert!(b[at("rust_entry")..at("__text_end")].chunks_exact(4).any(|w| {
        u32::from_le_bytes(w.try_into().unwrap()) & !31 == 0xd53b_e040
    }), "Rust entry must contain MRS <Xt>, CNTVCT_EL0");
    assert!(image.functions_compiled_o3 > 0 && image.asm_blocks_assembled > 0);
    assert_eq!(image.sha256, relax_base::sha256::sha256(b));
    s.format = KernelFormat::Elf64;
    let elf = compile_kernel_o3(&session, &s).unwrap();
    check_elf(&elf, 183);
    assert_eq!(image.symbols, elf.symbols, "the two containers share the same target layout");
    let ph = u64_at(&elf.bytes, 32) as usize;
    for i in 0..3 {
        let p = ph + i * 56;
        let file = u64_at(&elf.bytes, p + 8) as usize;
        let offset = (u64_at(&elf.bytes, p + 16) - s.link_base) as usize;
        let len = u64_at(&elf.bytes, p + 32) as usize;
        let expected = &image.bytes[offset..offset + len];
        let segment = &elf.bytes[file..file + len];
        if i == 0 {
            // Only the flat container fills a zero image_size in this input header.
            assert_eq!(u64_at(segment, 16), 0);
            assert_eq!(&segment[..16], &expected[..16]);
            assert_eq!(&segment[24..], &expected[24..]);
        } else {
            assert_eq!(segment, expected, "load segment {i} must be independent of compiler-process addresses");
        }
    }
    s.format = KernelFormat::Arm64LinuxImage;
    s.entry_symbol = "rust_entry".into();
    let why = compile_kernel_o3(&session, &s).err().expect("flat Image entry must point to its boot header");
    assert!(why.contains("rust_entry") && why.contains("offset zero"), "{why}");
}

/// A frame no 64 KiB thread stack has room for stops the build, by name, also behind an early return
/// and where it is too large for an immediate.
#[test]
fn aot_arm64_kernel_refuses_a_frame_that_fills_a_thread_stack() {
    let build = |bytes: usize| {
        let source = ARM64_SOURCE.replace("    value\n}", &format!("    buffered(value)\n}}\n\n#[inline(never)]\nfn buffered(value: u64) -> u64 {{\n    if value == 7 {{ return 0; }}\n    let mut buffer = [0u8; {bytes}];\n    let at = buffer.as_mut_ptr();\n    unsafe {{ core::arch::asm!(\"strb wzr, [{{}}]\", in(reg) at); }}\n    value ^ unsafe {{ at.add(value as usize % {bytes}).read_volatile() }} as u64\n}}"));
        assert!(source.contains("fn buffered"));
        let fixture = Fixture::new(&source);
        let mut s = spec(KernelArch::Aarch64, &fixture.0);
        s.format = KernelFormat::Arm64LinuxImage;
        compile_kernel_o3(&Arc::new(crate::Session::default()), &s)
    };
    let frame = |bytes: usize| {
        let (name, frame) = build(bytes).unwrap().largest_frames.swap_remove(0);
        assert!(name.contains("buffered"), "{name}");
        frame as usize
    };
    const LIMIT: usize = 48 << 10;
    let beside = frame(40_000) - 40_000;
    assert!((16..400).contains(&beside), "{beside} bytes beside the buffer");
    assert_eq!(frame(LIMIT - beside), LIMIT, "the largest frame a build takes");
    for bytes in [LIMIT + 16, (16 << 20) + beside, 40 << 20] {
        let why = build(bytes - beside).err().expect("a frame above the limit must be refused");
        assert!(why.contains("buffered") && why.contains(&format!("stack frame of {bytes} ")), "{why}");
    }
}

const X64_SOURCE: &str = r##"
#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .macro park_cpu
.Lpark:
    hlt
    jmp .Lpark
    .endm
"#);
core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    cli
    cld
    lea rsp, [rip + stack_top]
    mov rdi, qword ptr [rip + seed]
    call rust_entry
    park_cpu
    .bss
    .balign 16
    .global stack_bottom, stack_top
stack_bottom:
    .zero 4096
stack_top:
    .rodata
    .global entry_pointer, seed
entry_pointer:
    .quad rust_entry
seed:
    .quad 7
"#);

#[no_mangle]
#[link_section = ".data.counter"]
pub static mut COUNTER: u64 = 0;

extern "C" { static __bss_end: u8; }

#[export_name = "rust_entry"]
pub unsafe extern "C" fn entry(n: u64) -> u64 {
    let end: u64;
    core::arch::asm!("pause", "lea {}, [rip + {}]", out(reg) end, sym __bss_end, options(nomem, nostack, preserves_flags));
    COUNTER = n ^ end;
    COUNTER
}
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;

#[test]
fn aot_x86_64_minimal_kernel_emits_valid_elf64() {
    let fixture = Fixture::new(X64_SOURCE);
    let s = spec(KernelArch::X86_64, &fixture.0);
    let elf = compile_kernel_o3(&Arc::new(crate::Session::default()), &s).unwrap();
    check_elf(&elf, 62);
    let data = elf.sections.iter().find(|section| section.name == ".data").unwrap();
    assert!(data.address <= elf.symbols["COUNTER"] && elf.symbols["COUNTER"] + 8 <= data.address + data.size,
        "the explicit link_section keeps even a zeroed static in initialized data");
    let b = &elf.bytes;
    let ph = u64_at(b, 32) as usize;
    let text = u64_at(b, ph + 8) as usize;
    assert_eq!(&b[text..text + 5], &[0xfa, 0xfc, 0x48, 0x8d, 0x25], "cli; cld; lea rsp, [rip + disp32]");
    assert_eq!(&b[text + 9..text + 12], &[0x48, 0x8b, 0x3d], "mov rdi, [rip + disp32]");
    assert_eq!(b[text + 16], 0xe8);
    for (next_ip, symbol) in [(9, "stack_top"), (16, "seed"), (21, "rust_entry")] {
        let displacement = i64::from(u32_at(b, text + next_ip - 4) as i32);
        assert_eq!((elf.entry_va + next_ip as u64).checked_add_signed(displacement), Some(elf.symbols[symbol]));
    }
    assert_eq!(b[text + 21], 0xf4, "parked CPU halts after the Rust entry returns");
    let park_target = match b[text + 22] {
        0xeb => 24 + i64::from(b[text + 23] as i8),
        0xe9 => 27 + i64::from(u32_at(b, text + 23) as i32),
        op => panic!("expected jump back to HLT, got {op:#x}"),
    };
    assert_eq!(park_target, 21);
    assert_eq!(elf.asm_blocks_assembled, 2, "macro definition and invocation come from separate blocks");
    let entry = text + (elf.symbols["rust_entry"] - elf.link_base) as usize;
    let text_end = text + u64_at(b, ph + 32) as usize;
    let site = b[entry..text_end].windows(9).position(|w| {
        w[..2] == [0xf3, 0x90] && w[2] & 0xf8 == 0x48 && w[3] == 0x8d && w[4] & 0xc7 == 0x05
    }).expect("inline PAUSE and RIP-relative LEA inside the O3 function");
    let end_pc = elf.symbols["rust_entry"] + site as u64 + 9;
    let disp = i64::from(u32_at(b, entry + site + 5) as i32);
    assert_eq!(end_pc.checked_add_signed(disp), Some(elf.symbols["__bss_end"]), "inline sym is a target linker symbol");
    let ro = ph + 56;
    let ptr = u64_at(b, ro + 8) + (elf.symbols["entry_pointer"] - u64_at(b, ro + 16));
    assert_eq!(u64_at(b, ptr as usize), elf.symbols["rust_entry"]);
}

fn elf_read_va<'a>(a: &'a KernelArtifact, va: u64, len: usize) -> &'a [u8] {
    let b = &a.bytes;
    let ph = u64_at(b, 32) as usize;
    let phnum = u16_at(b, 56) as usize;
    for i in 0..phnum {
        let p = ph + i * 56;
        let off = u64_at(b, p + 8);
        let seg_va = u64_at(b, p + 16);
        let filesz = u64_at(b, p + 32);
        if va >= seg_va && va + len as u64 <= seg_va + filesz {
            let at = (off + (va - seg_va)) as usize;
            return &b[at..at + len];
        }
    }
    panic!("VA {va:#x} (len {len}) not present in any ELF file-backed PT_LOAD segment");
}

#[test]
fn aot_kernel_const_fn_statics_and_const_blocks() {
    let os = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../os");
    let src = r##"
#![no_std]
#![no_main]
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    call rust_entry
1:  hlt
    jmp 1b
"#);

core::arch::global_asm!(r#"
    .rodata
    .global CFG_BYTES
CFG_BYTES:
    .byte {on}, {off}, {not_on}, {flags}
"#,
    on = const cfg!(feature = "on") as u8,
    off = const cfg!(feature = "off") as u8,
    not_on = const !cfg!(feature = "on") as u8,
    flags = const if cfg!(feature = "on") { 0xc } else { 0xa },
);

#[repr(C)]
pub struct Slot { seq: AtomicU64, tag: AtomicU32 }
#[repr(C)]
pub struct Ring { slots: [Slot; 4], len: usize }
impl Ring {
    pub const fn new() -> Self {
        let mut slots = [const { Slot { seq: AtomicU64::new(0), tag: AtomicU32::new(9) } }; 4];
        let mut i = 0;
        while i < slots.len() {
            slots[i].seq = AtomicU64::new(i as u64 * 3);
            i += 1;
        }
        Self { len: slots.len(), slots }
    }
}

#[no_mangle]
pub static RING: Ring = Ring::new();

#[repr(C)]
pub struct KLock<T> {
    ticket: AtomicU32,
    serving: AtomicU32,
    val: UnsafeCell<T>,
}
unsafe impl<T: Send> Sync for KLock<T> {}
impl<T> KLock<T> {
    pub const fn new(val: T) -> Self {
        Self { ticket: AtomicU32::new(0), serving: AtomicU32::new(0), val: UnsafeCell::new(val) }
    }
    pub fn peek(&self) -> *const T { self.val.get() }
}

#[no_mangle]
pub static TICK_COUNT: AtomicU64 = AtomicU64::new(0x1122_3344_5566_7788);

#[no_mangle]
pub static LOCKED_SEED: KLock<u64> = KLock::new(0xCAFE_BABE_DEAD_BEEF);

#[no_mangle]
pub static PER_CPU_HITS: [AtomicUsize; 16] = [const { AtomicUsize::new(0x42) }; 16];

#[no_mangle]
pub static PER_CPU_ZERO: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];

#[no_mangle]
pub extern "C" fn rust_entry() -> u64 {
    unsafe {
        let a = core::ptr::read_volatile(&TICK_COUNT as *const AtomicU64 as *const u64);
        let b = core::ptr::read_volatile(LOCKED_SEED.peek());
        let c = core::ptr::read_volatile((&PER_CPU_HITS as *const [AtomicUsize; 16] as *const usize).add(15)) as u64;
        let d = core::ptr::read_volatile(&PER_CPU_ZERO as *const [AtomicUsize; 16] as *const usize) as u64;
        let e = core::ptr::read_volatile(&RING.len) as u64;
        let magic = makepad_os_core::abi::BOOT_INFO_MAGIC ^ makepad_os_core::arm64::tcr_el1(0);
        a ^ b ^ c ^ d ^ e ^ magic
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;
    let fixture = Fixture::new(src);
    let mut s = spec(KernelArch::X86_64, &fixture.0);
    s.features.push("on".into());
    s.deps.push(KernelDep {
        name: "makepad_os_abi".into(),
        root: os.join("abi/src/lib.rs").to_str().unwrap().into(),
        edition: 2021,
        deps: vec![],
        features: vec![],
    });
    s.deps.push(KernelDep {
        name: "relax_pool_wire".into(),
        root: os.join("../libs/relax/pool_wire/src/lib.rs").to_str().unwrap().into(),
        edition: 2021,
        deps: vec![],
        features: vec![],
    });
    s.deps.push(KernelDep {
        name: "makepad_os_core".into(),
        root: os.join("core/src/lib.rs").to_str().unwrap().into(),
        edition: 2021,
        deps: vec!["makepad_os_abi".into(), "relax_pool_wire".into()],
        features: vec![],
    });
    let elf = compile_kernel_o3(&Arc::new(crate::Session::default()), &s).unwrap();
    let tick_va = elf.symbols["TICK_COUNT"];
    assert_eq!(u64::from_le_bytes(elf_read_va(&elf, tick_va, 8).try_into().unwrap()), 0x1122_3344_5566_7788);
    let lock_va = elf.symbols["LOCKED_SEED"];
    let lock_bytes = elf_read_va(&elf, lock_va, 16);
    assert_eq!(u32::from_le_bytes(lock_bytes[0..4].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(lock_bytes[4..8].try_into().unwrap()), 0);
    assert_eq!(u64::from_le_bytes(lock_bytes[8..16].try_into().unwrap()), 0xCAFE_BABE_DEAD_BEEF);
    let hits_va = elf.symbols["PER_CPU_HITS"];
    let hits_bytes = elf_read_va(&elf, hits_va, 16 * 8);
    for i in 0..16 {
        assert_eq!(u64::from_le_bytes(hits_bytes[i * 8..(i + 1) * 8].try_into().unwrap()), 0x42);
    }
    let bss = elf.sections.iter().find(|sec| sec.name == ".bss").unwrap();
    let zero_va = elf.symbols["PER_CPU_ZERO"];
    assert!(zero_va >= bss.address && zero_va + 128 <= bss.address + bss.size,
        "all-zero const-block AtomicUsize array must land in .bss");
    let ring = elf_read_va(&elf, elf.symbols["RING"], 72);
    for i in 0..4 {
        assert_eq!((u64_at(ring, i * 16), u32_at(ring, i * 16 + 8)), (i as u64 * 3, 9), "slot {i} of a local array sized by .len()");
    }
    assert_eq!(u64_at(ring, 64), 4);
    assert_eq!(elf_read_va(&elf, elf.symbols["CFG_BYTES"], 4), [1, 0, 0, 0xc], "cfg!(..) operands follow the kernel's features");
}

#[test]
fn aot_kernel_fn_ptr_table_and_rodata_slices() {
    let src = r##"
#![no_std]
#![no_main]

core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    call rust_entry
1:  hlt
    jmp 1b
"#);

extern "C" fn isr_stub<const VEC: u8>() -> u64 {
    VEC as u64
}

macro_rules! isr_table_16 {
    ($base:expr) => {
        [
            isr_stub::<{ $base + 0 }>, isr_stub::<{ $base + 1 }>,
            isr_stub::<{ $base + 2 }>, isr_stub::<{ $base + 3 }>,
            isr_stub::<{ $base + 4 }>, isr_stub::<{ $base + 5 }>,
            isr_stub::<{ $base + 6 }>, isr_stub::<{ $base + 7 }>,
            isr_stub::<{ $base + 8 }>, isr_stub::<{ $base + 9 }>,
            isr_stub::<{ $base + 10 }>, isr_stub::<{ $base + 11 }>,
            isr_stub::<{ $base + 12 }>, isr_stub::<{ $base + 13 }>,
            isr_stub::<{ $base + 14 }>, isr_stub::<{ $base + 15 }>,
        ]
    };
}

#[no_mangle]
#[used]
pub static ISR_TABLE: [extern "C" fn() -> u64; 16] = isr_table_16!(0);

#[no_mangle]
pub extern "C" fn pal_ping(x: u64) -> u64 { x.wrapping_add(1) }

#[no_mangle]
pub extern "C" fn pal_pong(x: u64) -> u64 { x.wrapping_mul(3) }

#[repr(C)]
pub struct PalTable {
    pub version: u64,
    pub ping: extern "C" fn(u64) -> u64,
    pub pong: extern "C" fn(u64) -> u64,
    pub banner: &'static str,
}

#[no_mangle]
#[used]
pub static KERNEL_PAL: PalTable = PalTable {
    version: 6,
    ping: pal_ping,
    pong: pal_pong,
    banner: "makepados-aot",
};

const fn make_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

#[no_mangle]
#[used]
pub static CRC32_TABLE: [u32; 256] = make_crc_table();

#[no_mangle]
pub extern "C" fn rust_entry(i: usize) -> u64 {
    unsafe {
        let f = *ISR_TABLE.as_ptr().add(i & 15);
        let v = (KERNEL_PAL.ping)(f());
        let c = *CRC32_TABLE.as_ptr().add(i & 255) as u64;
        let b = *KERNEL_PAL.banner.as_bytes().as_ptr() as u64;
        (KERNEL_PAL.pong)(v ^ c ^ b)
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;
    let fixture = Fixture::new(src);
    let s = spec(KernelArch::X86_64, &fixture.0);
    let elf = compile_kernel_o3(&Arc::new(crate::Session::default()), &s).unwrap();

    let text_start = elf.symbols["__text_start"];
    let text_end = elf.symbols["__text_end"];
    let ro_start = elf.symbols["__rodata_start"];
    let ro_end = elf.symbols["__rodata_end"];

    // Every ISR_TABLE entry must be a distinct target VA inside .text (zero host addresses!).
    let isr_va = elf.symbols["ISR_TABLE"];
    assert!(isr_va >= ro_start && isr_va < ro_end, "immutable fn ptr table must live in RO segment (.data.rel.ro)");
    let isr_bytes = elf_read_va(&elf, isr_va, 16 * 8);
    let mut seen = std::collections::BTreeSet::new();
    for i in 0..16 {
        let fn_va = u64::from_le_bytes(isr_bytes[i * 8..(i + 1) * 8].try_into().unwrap());
        assert!(fn_va >= text_start && fn_va < text_end, "ISR_TABLE[{i}] = {fn_va:#x} outside .text [{text_start:#x}..{text_end:#x})");
        assert!(seen.insert(fn_va), "ISR_TABLE[{i}] aliases another stub");
    }

    // KERNEL_PAL fn pointers and banner &str must resolve to exact target VAs!
    let pal_va = elf.symbols["KERNEL_PAL"];
    let pal_bytes = elf_read_va(&elf, pal_va, 40);
    assert_eq!(u64::from_le_bytes(pal_bytes[0..8].try_into().unwrap()), 6);
    assert_eq!(u64::from_le_bytes(pal_bytes[8..16].try_into().unwrap()), elf.symbols["pal_ping"]);
    assert_eq!(u64::from_le_bytes(pal_bytes[16..24].try_into().unwrap()), elf.symbols["pal_pong"]);
    let str_ptr = u64::from_le_bytes(pal_bytes[24..32].try_into().unwrap());
    let str_len = u64::from_le_bytes(pal_bytes[32..40].try_into().unwrap());
    assert!(str_ptr >= ro_start && str_ptr < ro_end, "banner ptr {str_ptr:#x} must be in .rodata");
    assert_eq!(str_len, 13);
    assert_eq!(elf_read_va(&elf, str_ptr, 13), b"makepados-aot");

    // CRC32_TABLE computed via const fn while loop must match exact IEEE CRC32 entries!
    let crc_va = elf.symbols["CRC32_TABLE"];
    assert!(crc_va >= ro_start && crc_va < ro_end);
    let crc_bytes = elf_read_va(&elf, crc_va, 256 * 4);
    assert_eq!(u32::from_le_bytes(crc_bytes[0..4].try_into().unwrap()), 0x0000_0000);
    assert_eq!(u32::from_le_bytes(crc_bytes[4..8].try_into().unwrap()), 0x7707_3096);
    assert_eq!(u32::from_le_bytes(crc_bytes[255 * 4..256 * 4].try_into().unwrap()), 0x2D02_EF8D);
}

#[test]
fn aot_kernel_zero_statics_go_to_bss() {
    let base_src = r##"
#![no_std]
#![no_main]
#[cfg(not(relax_standalone))]
compile_error!("a kernel's source marks are written under this cfg");
use core::sync::atomic::{AtomicU64, Ordering};
core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    call rust_entry
1:  hlt
    jmp 1b
"#);
#[no_mangle]
pub static mut SMALL_DATA: u64 = 1;
#[no_mangle]
pub extern "C" fn rust_entry() -> u64 {
    unsafe { SMALL_DATA }
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;
    let bss_src = r##"
#![no_std]
#![no_main]
use core::sync::atomic::{AtomicU64, Ordering};
core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    call rust_entry
1:  hlt
    jmp 1b
"#);
#[no_mangle]
pub static mut SMALL_DATA: u64 = 1;
#[no_mangle]
#[used]
pub static BIG_ZERO_BSS: [AtomicU64; 8192] = [const { AtomicU64::new(0) }; 8192];
#[no_mangle]
pub extern "C" fn rust_entry() -> u64 {
    unsafe {
        let z = core::ptr::read_volatile((&BIG_ZERO_BSS as *const [AtomicU64; 8192] as *const u64).add(8191));
        SMALL_DATA ^ z
    }
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;
    let session = Arc::new(crate::Session::default());
    let f_base = Fixture::new(base_src);
    let f_bss = Fixture::new(bss_src);
    let a_base = compile_kernel_o3(&session, &spec(KernelArch::X86_64, &f_base.0)).unwrap();
    let a_bss = compile_kernel_o3(&session, &spec(KernelArch::X86_64, &f_bss.0)).unwrap();

    // RW PT_LOAD is segment index 2 (flags == 6).
    let rw_filesz_memsz = |a: &KernelArtifact| {
        let ph = u64_at(&a.bytes, 32) as usize;
        let p = ph + 2 * 56;
        assert_eq!(u32_at(&a.bytes, p + 4), 6);
        (u64_at(&a.bytes, p + 32), u64_at(&a.bytes, p + 40))
    };
    let (base_filesz, base_memsz) = rw_filesz_memsz(&a_base);
    let (bss_filesz, bss_memsz) = rw_filesz_memsz(&a_bss);
    assert_eq!(bss_filesz, base_filesz, "64 KiB zero static must add 0 bytes to RW p_filesz");
    assert!(bss_memsz >= base_memsz + 65536, "64 KiB zero static must be accounted for in p_memsz");
    assert_eq!(a_bss.bytes.len(), a_base.bytes.len(), "64 KiB zero static must add 0 bytes to ELF file size");
    let big_va = a_bss.symbols["BIG_ZERO_BSS"];
    assert!(big_va >= a_bss.symbols["__bss_start"] && big_va + 65536 <= a_bss.symbols["__bss_end"]);

    // The zeros after its one set word are .bss too, from the next page on.
    let tail_src = bss_src.replace("= [const { AtomicU64::new(0) }; 8192]", "= { let mut a = [const { AtomicU64::new(0) }; 8192]; a[0] = AtomicU64::new(7); a }");
    let f_tail = Fixture::new(&tail_src);
    let a_tail = compile_kernel_o3(&session, &spec(KernelArch::X86_64, &f_tail.0)).unwrap();
    let big_va = a_tail.symbols["BIG_ZERO_BSS"];
    let (start, end) = (a_tail.symbols["__bss_start"], a_tail.symbols["__bss_end"]);
    assert!(big_va < start && start <= big_va + 8 + 4095 && start % 4096 == 0 && big_va + 65536 <= end);
    assert_eq!(a_tail.symbols["__data_end"], start);
    assert_eq!(elf_read_va(&a_tail, big_va, 8), 7u64.to_le_bytes());
    let small_va = a_tail.symbols["SMALL_DATA"];
    assert!(small_va < big_va, "the data with the zeros is last");
    assert_eq!(elf_read_va(&a_tail, small_va, 8), 1u64.to_le_bytes());
    let (tail_filesz, tail_memsz) = rw_filesz_memsz(&a_tail);
    assert!(tail_filesz <= base_filesz + 4096 && tail_memsz >= 65536, "{tail_filesz} of {tail_memsz} bytes stored");
}

#[test]
fn aot_kernel_foreign_fn_and_static_addr_of() {
    let x64_src = r##"
#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    call rust_entry
1:  hlt
    jmp 1b
    .global asm_add42
asm_add42:
    lea rax, [rdi + 42]
    ret
    .rodata
    .global asm_magic_sym
asm_magic_sym:
    .quad 0x1337_C0DE_55AA_9966
"#);

extern "C" {
    fn asm_add42(x: u64) -> u64;
    static asm_magic_sym: u64;
}

#[no_mangle]
#[used]
pub static FOREIGN_TABLE: [unsafe extern "C" fn(u64) -> u64; 1] = [asm_add42];

#[no_mangle]
#[used]
pub static FOREIGN_PTR: *const u64 = &raw const asm_magic_sym;

#[no_mangle]
pub unsafe extern "C" fn rust_entry(x: u64) -> u64 {
    let f: unsafe extern "C" fn(u64) -> u64 = asm_add42;
    let a = asm_add42(x);
    let b = f(x);
    let c = (FOREIGN_TABLE[0])(x);
    let addr = core::ptr::addr_of!(asm_magic_sym) as u64;
    let val = core::ptr::read_volatile(FOREIGN_PTR);
    a ^ b ^ c ^ addr ^ val
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;
    let arm64_src = r##"
#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .section .head.text, "ax"
    .global _start
_start:
    b boot
    .long 0
    .quad 0
    .quad 0
    .quad 0
    .zero 24
    .long 0x644d5241
    .long 0
    .text
boot:
    bl rust_entry
1:  wfe
    b 1b
    .global asm_add42
asm_add42:
    add x0, x0, #42
    ret
    .rodata
    .global asm_magic_sym
asm_magic_sym:
    .quad 0x1337_C0DE_55AA_9966
"#);

extern "C" {
    fn asm_add42(x: u64) -> u64;
    static asm_magic_sym: u64;
}

#[no_mangle]
#[used]
pub static FOREIGN_TABLE: [unsafe extern "C" fn(u64) -> u64; 1] = [asm_add42];

#[no_mangle]
#[used]
pub static FOREIGN_PTR: *const u64 = &raw const asm_magic_sym;

#[no_mangle]
pub unsafe extern "C" fn rust_entry(x: u64) -> u64 {
    let f: unsafe extern "C" fn(u64) -> u64 = asm_add42;
    let a = asm_add42(x);
    let b = f(x);
    let c = (FOREIGN_TABLE[0])(x);
    let addr = core::ptr::addr_of!(asm_magic_sym) as u64;
    let val = core::ptr::read_volatile(FOREIGN_PTR);
    a ^ b ^ c ^ addr ^ val
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;
    let session = Arc::new(crate::Session::default());
    for (arch, src) in [(KernelArch::X86_64, x64_src), (KernelArch::Aarch64, arm64_src)] {
        let fixture = Fixture::new(src);
        let elf = compile_kernel_o3(&session, &spec(arch, &fixture.0)).unwrap();
        let fn_va = elf.symbols["asm_add42"];
        let sym_va = elf.symbols["asm_magic_sym"];
        let tbl_va = elf.symbols["FOREIGN_TABLE"];
        let ptr_va = elf.symbols["FOREIGN_PTR"];
        assert_eq!(u64::from_le_bytes(elf_read_va(&elf, tbl_va, 8).try_into().unwrap()), fn_va, "{arch:?}: FOREIGN_TABLE[0] must relocate to asm_add42");
        assert_eq!(u64::from_le_bytes(elf_read_va(&elf, ptr_va, 8).try_into().unwrap()), sym_va, "{arch:?}: FOREIGN_PTR must relocate to asm_magic_sym");
        assert_eq!(u64::from_le_bytes(elf_read_va(&elf, sym_va, 8).try_into().unwrap()), 0x1337_C0DE_55AA_9966);
    }
}

#[test]
fn aot_kernel_global_allocator_vec_box_roundtrip() {
    let src = r##"
#![no_std]
#![no_main]
extern crate alloc;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};

core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    call rust_entry
1:  hlt
    jmp 1b
"#);

struct BumpAlloc {
    arena: UnsafeCell<[u8; 4096]>,
    next: AtomicUsize,
}
unsafe impl Sync for BumpAlloc {}
impl BumpAlloc {
    const fn new() -> Self {
        Self { arena: UnsafeCell::new([0u8; 4096]), next: AtomicUsize::new(0) }
    }
}
unsafe impl GlobalAlloc for BumpAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align().max(1);
        let mask = align - 1;
        let mut cur = self.next.load(Ordering::Relaxed);
        loop {
            let aligned = (cur + mask) & !mask;
            let end = aligned.saturating_add(layout.size());
            if end > 4096 {
                return core::ptr::null_mut();
            }
            match self.next.compare_exchange_weak(cur, end, Ordering::SeqCst, Ordering::Relaxed) {
                Ok(_) => return (self.arena.get() as *mut u8).add(aligned),
                Err(v) => cur = v,
            }
        }
    }
    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
}

#[global_allocator]
#[no_mangle]
static KERNEL_ALLOC: BumpAlloc = BumpAlloc::new();

#[no_mangle]
pub extern "C" fn rust_entry(n: usize) -> u64 {
    let b = Box::new(0x1234_5678u64);
    let mut v: Vec<u64> = Vec::new();
    let mut i = 0usize;
    while i < n && i < 16 {
        v.push((i as u64).wrapping_mul(3).wrapping_add(*b));
        i += 1;
    }
    let mut sum = 0u64;
    for x in &v {
        sum = sum.wrapping_add(*x);
    }
    drop(v);
    drop(b);
    sum
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;
    let fixture = Fixture::new(src);
    let mut s = spec(KernelArch::X86_64, &fixture.0);
    s.alloc_root = Some(concat!(env!("CARGO_MANIFEST_DIR"), "/std/alloc/lib.rs").into());
    let elf = compile_kernel_o3(&Arc::new(crate::Session::default()), &s).unwrap();
    let alloc_va = elf.symbols["KERNEL_ALLOC"];
    let bss = elf.sections.iter().find(|sec| sec.name == ".bss").unwrap();
    assert!(alloc_va >= bss.address && alloc_va + 4096 <= bss.address + bss.size,
        "all-zero BumpAlloc static must land in .bss");
    assert!(!elf.symbols.contains_key("relax_alloc_error"), "must not reference host relax_alloc_error");
    assert!(elf.functions_compiled_o3 >= 5, "Vec/Box + __rg_alloc/__rg_dealloc shims compiled");
}

#[test]
fn aot_kernel_panic_handler_location_rodata() {
    let src = r##"
#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    call rust_entry
1:  hlt
    jmp 1b
"#);

#[no_mangle]
pub static mut LAST_PANIC_LINE: u32 = 0;

#[no_mangle]
pub static mut LAST_PANIC_COL: u32 = 0;

#[no_mangle]
pub extern "C" fn rust_entry(arr: &[u64; 4], idx: usize, denom: u64) -> u64 {
    let a = arr[idx]; // line 20: bounds panic
    if denom == 0 {
        panic!("explicit kernel panic {}", idx);
    }
    a / denom // line 24: div-by-zero panic_site
}

#[panic_handler]
#[no_mangle]
pub fn kernel_panic_handler(info: &core::panic::PanicInfo<'_>) -> ! {
    if let Some(loc) = info.location() {
        unsafe {
            core::ptr::write_volatile(&raw mut LAST_PANIC_LINE, loc.line());
            core::ptr::write_volatile(&raw mut LAST_PANIC_COL, loc.column());
        }
    }
    loop {}
}
"##;
    let fixture = Fixture::new(src);
    let s = spec(KernelArch::X86_64, &fixture.0);
    let elf = compile_kernel_o3(&Arc::new(crate::Session::default()), &s).unwrap();
    assert!(elf.symbols.contains_key("kernel_panic_handler"), "target #[panic_handler] must be linked");
    assert!(!elf.symbols.contains_key("panic_site"), "no host panic_site symbol");
    assert!(!elf.symbols.contains_key("panic_bounds"), "no host panic_bounds symbol");
    assert!(!elf.symbols.contains_key("panic_impl"), "no host panic_impl symbol");

    // Verify .rodata contains the nul-terminated source path and a Location record with line 20!
    let ro_start = elf.symbols["__rodata_start"];
    let ro_end = elf.symbols["__rodata_end"];
    let ro_bytes = elf_read_va(&elf, ro_start, (ro_end - ro_start) as usize);
    let file_name = fixture.0.to_str().unwrap().as_bytes();
    let mut needle = file_name.to_vec();
    needle.push(0);
    let file_off = ro_bytes.windows(needle.len()).position(|w| w == needle.as_slice())
        .expect("nul-terminated source file path must be emitted in .rodata");
    let file_va = ro_start + file_off as u64;
    let file_len = needle.len() as u64;

    // Search .rodata for a Location record referencing file_va/file_len and the exact bounds-check line!
    let expected_line = src.lines().position(|l| l.contains("bounds panic")).unwrap() as u32 + 1;
    let mut found_bounds_loc = false;
    for chunk_off in (0..ro_bytes.len().saturating_sub(24)).step_by(8) {
        let p = u64::from_le_bytes(ro_bytes[chunk_off..chunk_off + 8].try_into().unwrap());
        let l = u64::from_le_bytes(ro_bytes[chunk_off + 8..chunk_off + 16].try_into().unwrap());
        if p == file_va && l == file_len {
            // Rust layout may place (line, col) either after or before the fat slice field.
            let after = ro_bytes.get(chunk_off + 16..chunk_off + 24).map(|b| (
                u32::from_le_bytes(b[0..4].try_into().unwrap()),
                u32::from_le_bytes(b[4..8].try_into().unwrap()),
            ));
            let before = chunk_off.checked_sub(8).and_then(|o| ro_bytes.get(o..o + 8)).map(|b| (
                u32::from_le_bytes(b[0..4].try_into().unwrap()),
                u32::from_le_bytes(b[4..8].try_into().unwrap()),
            ));
            if after.is_some_and(|(ln, c)| ln == expected_line && c > 0)
                || before.is_some_and(|(ln, c)| ln == expected_line && c > 0)
            {
                found_bounds_loc = true;
                break;
            }
        }
    }
    assert!(found_bounds_loc, "expected .rodata core::panic::Location pointing to line {expected_line} of bounds check");
}

#[test]
fn aot_kernel_u128_div_and_memops_no_simd() {
    // 1. Differential correctness oracle: compile Relax's ACTUAL std/compiler_builtins/src/lib.rs
    // through compile_kernel_o3 for the host architecture, map the AOT-emitted .text executable,
    // and verify every single builtin's machine code output bit-for-bit against rustc!
    let host_arch = if cfg!(target_arch = "aarch64") { KernelArch::Aarch64 } else { KernelArch::X86_64 };
    let cb_harness = if host_arch == KernelArch::Aarch64 {
        r##"
#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    b rust_entry
"#);
extern "C" {
    fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8;
    fn memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8;
    fn memset(dst: *mut u8, c: i32, n: usize) -> *mut u8;
    fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32;
    fn bcmp(a: *const u8, b: *const u8, n: usize) -> i32;
    fn strlen(s: *const u8) -> usize;
    fn __udivmodti4(a: u128, b: u128, rem: *mut u128) -> u128;
    fn __udivti3(a: u128, b: u128) -> u128;
    fn __umodti3(a: u128, b: u128) -> u128;
    fn __divti3(a: i128, b: i128) -> i128;
    fn __modti3(a: i128, b: i128) -> i128;
    fn __multi3(a: i128, b: i128) -> i128;
}
#[no_mangle]
pub unsafe extern "C" fn rust_entry(p: *mut u8, q: *const u8) -> u128 {
    let mut rem = 0u128;
    let _ = memcpy(p, q, 0);
    let _ = memmove(p, q, 0);
    let _ = memset(p, 0, 0);
    let _ = memcmp(p, q, 0);
    let _ = bcmp(p, q, 0);
    let _ = strlen(q);
    __udivmodti4(1, 1, &mut rem)
        ^ __udivti3(1, 1)
        ^ __umodti3(1, 1)
        ^ (__divti3(1, 1) as u128)
        ^ (__modti3(1, 1) as u128)
        ^ (__multi3(1, 1) as u128)
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##
    } else {
        r##"
#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    jmp rust_entry
"#);
extern "C" {
    fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8;
    fn memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8;
    fn memset(dst: *mut u8, c: i32, n: usize) -> *mut u8;
    fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32;
    fn bcmp(a: *const u8, b: *const u8, n: usize) -> i32;
    fn strlen(s: *const u8) -> usize;
    fn __udivmodti4(a: u128, b: u128, rem: *mut u128) -> u128;
    fn __udivti3(a: u128, b: u128) -> u128;
    fn __umodti3(a: u128, b: u128) -> u128;
    fn __divti3(a: i128, b: i128) -> i128;
    fn __modti3(a: i128, b: i128) -> i128;
    fn __multi3(a: i128, b: i128) -> i128;
}
#[no_mangle]
pub unsafe extern "C" fn rust_entry(p: *mut u8, q: *const u8) -> u128 {
    let mut rem = 0u128;
    let _ = memcpy(p, q, 0);
    let _ = memmove(p, q, 0);
    let _ = memset(p, 0, 0);
    let _ = memcmp(p, q, 0);
    let _ = bcmp(p, q, 0);
    let _ = strlen(q);
    __udivmodti4(1, 1, &mut rem)
        ^ __udivti3(1, 1)
        ^ __umodti3(1, 1)
        ^ (__divti3(1, 1) as u128)
        ^ (__modti3(1, 1) as u128)
        ^ (__multi3(1, 1) as u128)
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##
    };
    let session = Arc::new(crate::Session::default());
    let cb_fix = Fixture::new(cb_harness);
    let host_elf = compile_kernel_o3(&session, &spec(host_arch, &cb_fix.0)).unwrap();
    let ph = u64_at(&host_elf.bytes, 32) as usize;
    let text_off = u64_at(&host_elf.bytes, ph + 8) as usize;
    let text_start = u64_at(&host_elf.bytes, ph + 16);
    let text_filesz = u64_at(&host_elf.bytes, ph + 32) as usize;
    let text_bytes = &host_elf.bytes[text_off..text_off + text_filesz];
    let mapped = relax_backend::exec::Code::new(text_bytes).expect("map AOT compiler_builtins .text");
    let fn_ptr = |name: &str| -> *const u8 {
        let off = (host_elf.symbols[name] - text_start) as usize;
        unsafe { mapped.ptr().add(off) }
    };
    let f_memcpy: unsafe extern "C" fn(*mut u8, *const u8, usize) -> *mut u8 = unsafe { std::mem::transmute(fn_ptr("memcpy")) };
    let f_memmove: unsafe extern "C" fn(*mut u8, *const u8, usize) -> *mut u8 = unsafe { std::mem::transmute(fn_ptr("memmove")) };
    let f_memset: unsafe extern "C" fn(*mut u8, i32, usize) -> *mut u8 = unsafe { std::mem::transmute(fn_ptr("memset")) };
    let f_memcmp: unsafe extern "C" fn(*const u8, *const u8, usize) -> i32 = unsafe { std::mem::transmute(fn_ptr("memcmp")) };
    let f_bcmp: unsafe extern "C" fn(*const u8, *const u8, usize) -> i32 = unsafe { std::mem::transmute(fn_ptr("bcmp")) };
    let f_strlen: unsafe extern "C" fn(*const u8) -> usize = unsafe { std::mem::transmute(fn_ptr("strlen")) };
    let f_udivmodti4: unsafe extern "C" fn(u128, u128, *mut u128) -> u128 = unsafe { std::mem::transmute(fn_ptr("__udivmodti4")) };
    let f_udivti3: unsafe extern "C" fn(u128, u128) -> u128 = unsafe { std::mem::transmute(fn_ptr("__udivti3")) };
    let f_umodti3: unsafe extern "C" fn(u128, u128) -> u128 = unsafe { std::mem::transmute(fn_ptr("__umodti3")) };
    let f_divti3: unsafe extern "C" fn(i128, i128) -> i128 = unsafe { std::mem::transmute(fn_ptr("__divti3")) };
    let f_modti3: unsafe extern "C" fn(i128, i128) -> i128 = unsafe { std::mem::transmute(fn_ptr("__modti3")) };
    let f_multi3: unsafe extern "C" fn(i128, i128) -> i128 = unsafe { std::mem::transmute(fn_ptr("__multi3")) };
    unsafe {
        let u_cases: &[(u128, u128)] = &[
            (0, 1), (1, 1), (7, 3), (u64::MAX as u128, 3),
            ((1u128 << 64) + 12345, 97),
            ((1u128 << 100) + 0xDEAD_BEEF_CAFE_BABE, (1u128 << 40) + 7),
            (u128::MAX, 1), (u128::MAX, 2), (u128::MAX, u64::MAX as u128),
            (u128::MAX, 1u128 << 64), (u128::MAX, u128::MAX),
            (1u128 << 127, (1u128 << 127) - 1),
            (0xFEDC_BA98_7654_3210_0123_4567_89AB_CDEF, 0x1_0000_0001_0000_0003),
        ];
        for &(a, b) in u_cases {
            let mut rem = 0u128;
            let q = f_udivmodti4(a, b, &mut rem);
            assert_eq!(q, a / b, "__udivmodti4 q for {a:#x} / {b:#x}");
            assert_eq!(rem, a % b, "__udivmodti4 r for {a:#x} % {b:#x}");
            assert_eq!(f_udivti3(a, b), a / b);
            assert_eq!(f_umodti3(a, b), a % b);
        }
        let i_cases: &[(i128, i128)] = &[
            (0, 1), (0, -1), (7, 2), (-7, 2), (7, -2), (-7, -2),
            (i128::MAX, 1), (i128::MAX, -1), (i128::MAX, 3), (i128::MAX, -3),
            (i128::MIN, 1), (i128::MIN, 2), (i128::MIN, -2), (i128::MIN, i128::MIN),
            (-((1i128 << 90) + 123456789), (1i128 << 35) + 13),
            ((1i128 << 90) + 123456789, -((1i128 << 35) + 13)),
        ];
        for &(a, b) in i_cases {
            assert_eq!(f_divti3(a, b), a / b, "__divti3 {a} / {b}");
            assert_eq!(f_modti3(a, b), a % b, "__modti3 {a} % {b}");
            assert_eq!(f_multi3(a, b), a.wrapping_mul(b), "__multi3 {a} * {b}");
        }
        for len in [0usize, 1, 7, 8, 9, 15, 16, 31, 32, 65] {
            let mut src = vec![0u8; len + 8];
            for (i, b) in src.iter_mut().enumerate() { *b = (i as u8).wrapping_mul(37).wrapping_add(11); }
            let mut dst = vec![0xAAu8; len + 8];
            f_memcpy(dst.as_mut_ptr(), src.as_ptr(), len);
            assert_eq!(&dst[..len], &src[..len], "memcpy aligned len={len}");
            f_memcpy(dst[1..].as_mut_ptr(), src[3..].as_ptr(), len);
            assert_eq!(&dst[1..1 + len], &src[3..3 + len], "memcpy unaligned len={len}");
            f_memset(dst.as_mut_ptr(), 0x5C, len);
            assert!(dst[..len].iter().all(|&b| b == 0x5C), "memset len={len}");
            assert_eq!(f_memcmp(src.as_ptr(), src.as_ptr(), len), 0);
            assert_eq!(f_bcmp(src.as_ptr(), src.as_ptr(), len), 0);
        }
        let mut mv = *b"0123456789ABCDEF";
        f_memmove(mv[4..].as_mut_ptr(), mv.as_ptr(), 10);
        assert_eq!(&mv, b"01230123456789EF", "overlapping forward memmove");
        let mut mv2 = *b"0123456789ABCDEF";
        f_memmove(mv2.as_mut_ptr(), mv2[4..].as_ptr(), 10);
        assert_eq!(&mv2, b"456789ABCDABCDEF", "overlapping backward memmove");
        assert_eq!(f_strlen(b"makepados\0".as_ptr()), 9);
    }
    drop(mapped);

    // 2. End-to-end AOT compilation for x86_64 linking compiler_builtins (zero SIMD enforced by compile_o3_for).
    let x64_src = r##"
#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    call rust_entry
1:  hlt
    jmp 1b
"#);

#[no_mangle]
pub unsafe extern "C" fn rust_entry(a: u128, b: u128, dst: *mut u8, src: *const u8, n: usize, s1: &str, s2: &str) -> u128 {
    core::ptr::copy_nonoverlapping(src, dst, n);
    core::ptr::write_bytes(dst, 0xAB, n);
    let q = a / b;
    let r = a % b;
    let sq = (a as i128) / (b as i128);
    let eq = (s1 == s2) as u128;
    q.wrapping_add(r).wrapping_add(sq as u128).wrapping_add(eq)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;
    let fixture = Fixture::new(x64_src);
    let elf = compile_kernel_o3(&session, &spec(KernelArch::X86_64, &fixture.0)).unwrap();
    assert!(elf.symbols.contains_key("__udivti3"), "target __udivti3 must be linked");
    assert!(elf.symbols.contains_key("__umodti3"), "target __umodti3 must be linked");
    assert!(elf.symbols.contains_key("__divti3"), "target __divti3 must be linked");
    assert!(elf.symbols.contains_key("memcpy"), "target memcpy must be linked");
    assert!(elf.symbols.contains_key("memset"), "target memset must be linked");
    kernel_verify::verify_x86_64_kernel_elf(&elf.bytes).expect("compiler_builtins x86_64 kernel must pass no-SIMD verifier");
}

/// The kernels we ship: their target, their features and their translation granule.
#[derive(Clone, Copy, Debug)]
enum Board { X86, M4, Rk3399, Rk3566, Microduck, Rpi5 }

const BOARDS: [Board; 6] = [Board::X86, Board::M4, Board::Rk3399, Board::Rk3566, Board::Microduck, Board::Rpi5];

impl Board {
    fn arch(self) -> KernelArch {
        if matches!(self, Board::X86) { KernelArch::X86_64 } else { KernelArch::Aarch64 }
    }
    fn page_size(self) -> u64 {
        if matches!(self, Board::M4) { 16384 } else { 4096 }
    }
    fn spec(self) -> KernelBuildSpec {
        let (features, default_features): (&[&str], _) = match self {
            Board::X86 => (&[], true),
            Board::M4 => (&["page-16k", "board-apple"], false),
            Board::Rk3399 => (&["board-rk3399"], false),
            Board::Rk3566 => (&["board-rk3566"], false),
            Board::Microduck => (&["board-microduck"], false),
            Board::Rpi5 => (&["board-rpi5"], false),
        };
        kernel_spec(self.arch(), features, default_features)
    }
}

fn kernel_spec(arch: KernelArch, features: &[&str], default_features: bool) -> KernelBuildSpec {
    let compiler = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (format, entry) = match arch {
        KernelArch::Aarch64 => (KernelFormat::Arm64LinuxImage, "_head"),
        KernelArch::X86_64 => (KernelFormat::Elf64, "_start"),
    };
    KernelBuildSpec::from_cargo_manifest_ex(
        &compiler.join("../../../os/kernel/Cargo.toml"), arch, format,
        kernel_verify::X86_64_KERNEL_LINK_BASE, entry, features, default_features, &compiler.join("std"),
    ).expect("resolve the real kernel manifest")
}

#[test]
fn from_cargo_manifest_resolves_each_board_and_rejects_external() {
    const RK3399: [&str; 8] = ["rk3399_display", "dho900_input", "rk3399_pcie_xdma", "dho900_fpga", "makepad_os_mali",
        "rk3399_net_usb", "rk3399_vepu", "makepad_os_dwc3_gadget"];
    const APPLE: [&str; 7] = ["apple_dart", "apple_rtkit", "apple_smc", "apple_hid_display", "apple_pcie", "apple_bcm57762", "apple_ans_nvme"];
    for board in BOARDS {
        let spec = board.spec();
        let deps: BTreeMap<_, _> = spec.deps.iter().map(|d| (d.name.as_str(), d)).collect();
        eprintln!("{board:?}: {} crates, root features {:?}\n  {}", deps.len() + 1, spec.features,
            spec.deps.iter().map(|d| format!("{}{:?}", d.name, d.features)).collect::<Vec<_>>().join(" "));
        assert_eq!(spec.root_crate_name, "makepados");
        assert!(spec.root_path.ends_with("src/main.rs"));
        assert!(spec.extra_cfgs.is_empty(), "{board:?}: a feature belongs to its crate");
        let features: &[&str] = match board {
            Board::X86 => &["board-rk3399", "default", "gic-v3", "uart8250"],
            Board::M4 => &["board-apple", "gic-v3", "page-16k", "uart8250"],
            Board::Rk3399 => &["board-rk3399", "gic-v3", "uart8250"],
            Board::Rk3566 => &["board-rk3566", "gic-v3", "uart8250"],
            Board::Microduck => &["board-microduck", "board-rk3566", "gic-v3", "uart8250"],
            Board::Rpi5 => &["board-rpi5"],
        };
        assert_eq!(spec.features, features);
        // The package's library is a crate of its own with the same features.
        let usb = deps["makepad_os_usb_class"];
        assert_eq!(usb.features, features);
        assert!(usb.root.ends_with("kernel/src/lib.rs"));
        for name in ["usb_hid", "usb_midi", "usb_cdc_acm", "usb_msc", "usb_cdc_net", "usb_audio", "usb_video"] {
            assert!(usb.deps.iter().any(|d| d == name), "USB library is missing {name}");
        }
        assert_eq!(deps["makepad_os_core"].features, ["alloc", "boot-font", "phys-mmio"]);
        assert!(deps["makepad_os_boot_font"].features.is_empty());
        for (names, on) in [(&RK3399[..], matches!(board, Board::Rk3399)), (&APPLE, matches!(board, Board::M4)),
            (&["makepad_os_rpi5_drivers"], matches!(board, Board::Rpi5)), (&["intel_nic"], matches!(board, Board::X86)),
            (&["dxl2", "lsm6dsv16x"], matches!(board, Board::Rk3566 | Board::Microduck)), (&["duck_ctl", "microduck_runtime"], matches!(board, Board::Microduck))] {
            for name in names { assert_eq!(deps.contains_key(name), on, "{board:?}: {name}"); }
        }
        // The shared PAL names the SoC crate on the Raspberry Pi too, and the RK3566 shares its blocks.
        assert_eq!(deps.contains_key("makepad_os_rk3399_soc"), matches!(board, Board::Rk3399 | Board::Rk3566 | Board::Microduck | Board::Rpi5), "{board:?}");
        if matches!(board, Board::M4) {
            assert!(deps.keys().all(|name| !name.contains("rk3399") && !name.contains("dho900")));
            assert!(deps["apple_pcie"].deps.iter().any(|d| d == "apple_dart"));
            assert_eq!(deps["makepad_os_wm"].features, ["no_std"]);
        }
    }
    let selftest = kernel_spec(KernelArch::X86_64, &["selftest"], true);
    assert_eq!(selftest.features, ["board-rk3399", "default", "gic-v3", "selftest", "uart8250"]);

    for dep in [r#"external = "1""#, r#"external = { git = "offline" }"#] {
        let fixture = Fixture::new(&format!("[package]\nname = 'kernel'\n[dependencies]\n{dep}\n"));
        let err = KernelBuildSpec::from_cargo_manifest(
            &fixture.0, KernelArch::X86_64, KernelFormat::Elf64, 0, "_start", &[], Path::new("."),
        ).unwrap_err();
        assert!(err.contains("external") && err.contains("local path"), "{err}");
    }
}

#[test]
fn from_cargo_manifest_evaluates_target_conditions() {
    let resolve = |condition: &str, kind: &str, arch| {
        let fixture = Fixture::new("");
        let dir = fixture.0.parent().unwrap();
        let manifest = dir.join("Cargo.toml");
        let child = dir.join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(child.join("Cargo.toml"), "[package]\nname = 'child'\n[lib]\n").unwrap();
        std::fs::write(&manifest, format!("[package]\nname = 'kernel'\n[target.'{condition}'.{kind}]\nchild = {{ path = 'child' }}\n")).unwrap();
        let spec = KernelBuildSpec::from_cargo_manifest(
            &manifest, arch, KernelFormat::Elf64, 0, "_start", &[], Path::new("."),
        );
        std::fs::remove_dir_all(&child).unwrap();
        std::fs::remove_file(&manifest).unwrap();
        spec.map(|spec| spec.deps.iter().any(|d| d.name == "child"))
    };
    for (condition, arm, x86) in [
        (r#"cfg(target_arch = "aarch64")"#, true, false),
        (r#"cfg(not(target_arch = "aarch64"))"#, false, true),
        (r#"cfg(not(not(target_arch = "aarch64")))"#, true, false),
        ("cfg(makepad_os)", false, false),
        ("cfg(not(makepad_os))", true, true),
    ] {
        assert_eq!(resolve(condition, "dependencies", KernelArch::Aarch64), Ok(arm), "{condition}");
        assert_eq!(resolve(condition, "dependencies", KernelArch::X86_64), Ok(x86), "{condition}");
        assert_eq!(resolve(condition, "dev-dependencies", KernelArch::Aarch64), Ok(false), "{condition}");
        assert_eq!(resolve(condition, "dev-dependencies", KernelArch::X86_64), Ok(false), "{condition}");
    }
    for condition in ["cfg(unix)", "cfg(not(unix))", r#"cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))"#] {
        let err = resolve(condition, "dependencies", KernelArch::Aarch64).unwrap_err();
        assert!(err.contains("unsupported kernel dependency condition"), "{err}");
    }
}

/// Build a minimal ELF64 object carrying `.text` + `.shstrtab` section headers so external
/// `objdump -d` can independently disassemble the executable segment emitted by `compile_kernel_o3`.
fn wrap_text_for_objdump(text: &[u8], vaddr: u64) -> Vec<u8> {
    let shstrtab = b"\0.text\0.shstrtab\0";
    let text_off = 64usize;
    let str_off = text_off + text.len();
    let sh_off = (str_off + shstrtab.len() + 7) & !7;
    let total = sh_off + 3 * 64;
    let mut out = vec![0u8; total];
    out[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    out[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    out[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[24..32].copy_from_slice(&vaddr.to_le_bytes());
    out[40..48].copy_from_slice(&(sh_off as u64).to_le_bytes());
    out[52..54].copy_from_slice(&64u16.to_le_bytes());
    out[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
    out[60..62].copy_from_slice(&3u16.to_le_bytes()); // e_shnum
    out[62..64].copy_from_slice(&2u16.to_le_bytes()); // e_shstrndx
    out[text_off..text_off + text.len()].copy_from_slice(text);
    out[str_off..str_off + shstrtab.len()].copy_from_slice(shstrtab);
    // Section 1: .text (SHT_PROGBITS = 1, SHF_ALLOC | SHF_EXECINSTR = 6)
    let s1 = sh_off + 64;
    out[s1..s1 + 4].copy_from_slice(&1u32.to_le_bytes());
    out[s1 + 4..s1 + 8].copy_from_slice(&1u32.to_le_bytes());
    out[s1 + 8..s1 + 16].copy_from_slice(&6u64.to_le_bytes());
    out[s1 + 16..s1 + 24].copy_from_slice(&vaddr.to_le_bytes());
    out[s1 + 24..s1 + 32].copy_from_slice(&(text_off as u64).to_le_bytes());
    out[s1 + 32..s1 + 40].copy_from_slice(&(text.len() as u64).to_le_bytes());
    out[s1 + 48..s1 + 56].copy_from_slice(&16u64.to_le_bytes());
    // Section 2: .shstrtab (SHT_STRTAB = 3)
    let s2 = sh_off + 128;
    out[s2..s2 + 4].copy_from_slice(&7u32.to_le_bytes());
    out[s2 + 4..s2 + 8].copy_from_slice(&3u32.to_le_bytes());
    out[s2 + 24..s2 + 32].copy_from_slice(&(str_off as u64).to_le_bytes());
    out[s2 + 32..s2 + 40].copy_from_slice(&(shstrtab.len() as u64).to_le_bytes());
    out[s2 + 48..s2 + 56].copy_from_slice(&1u64.to_le_bytes());
    out
}

#[test]
fn relax_aot_compiles_real_x86_64_kernel() {
    verify_real_x86_64_kernel(Board::X86.spec());
}

#[test]
fn relax_aot_compiles_real_x86_64_kernel_selftest() {
    verify_real_x86_64_kernel(kernel_spec(KernelArch::X86_64, &["selftest"], true));
}

fn verify_real_x86_64_kernel(s: KernelBuildSpec) {
    let artifact = compile_and_audit_real_kernel(&s);
    let info = kernel_verify::verify_x86_64_kernel_elf(&artifact.bytes)
        .expect("Relax-compiled real x86_64 MakepadOS kernel must pass W^X and zero-SIMD verification");
    assert_eq!(info.link_base, kernel_verify::X86_64_KERNEL_LINK_BASE);
    assert_eq!(info.entry_va, artifact.entry_va);
    assert_eq!(artifact.symbols["__kernel_start"], kernel_verify::X86_64_KERNEL_LINK_BASE);
    assert_eq!(artifact.symbols["_start"], kernel_verify::X86_64_KERNEL_LINK_BASE);
    for sym in ["__text_start", "__text_end", "__rodata_start", "__rodata_end", "__data_start", "__data_end", "__bss_start", "__bss_end", "__kernel_end", "__image_size"] {
        assert!(artifact.symbols.contains_key(sym), "missing linker symbol {sym}");
    }
    assert!(artifact.symbols["__text_start"] < artifact.symbols["__text_end"]);
    assert!(artifact.symbols["__text_end"] <= artifact.symbols["__rodata_start"]);
    assert!(artifact.symbols["__rodata_end"] <= artifact.symbols["__data_start"]);
    assert!(artifact.symbols["__data_end"] <= artifact.symbols["__bss_start"]);
    assert!(artifact.symbols["__bss_start"] < artifact.symbols["__bss_end"]);
    assert!(artifact.image_size <= kernel_verify::KEXEC_MAX_BYTES as u64);
    assert!(artifact.functions_compiled_o3 >= 300, "expected full real x86_64 kernel, got {} fns", artifact.functions_compiled_o3);
    assert!(artifact.asm_blocks_assembled >= 1);

    // Cross-check the entire executable segment with external `objdump -d` if installed (same rules as check_no_simd.sh).
    if let Ok(ver) = std::process::Command::new("objdump").arg("--version").output() {
        if ver.status.success() {
            let ph = u64_at(&artifact.bytes, 32) as usize;
            let text_off = u64_at(&artifact.bytes, ph + 8) as usize;
            let text_va = u64_at(&artifact.bytes, ph + 16);
            let text_len = u64_at(&artifact.bytes, ph + 32) as usize;
            let wrapped = wrap_text_for_objdump(&artifact.bytes[text_off..text_off + text_len], text_va);
            let fixture = Fixture::new("");
            let tmp = fixture.0.with_extension("elf");
            std::fs::write(&tmp, &wrapped).unwrap();
            let dis = std::process::Command::new("objdump")
                .args(["-d", "--no-show-raw-insn", tmp.to_str().unwrap()])
                .output()
                .unwrap();
            let _ = std::fs::remove_file(&tmp);
            assert!(dis.status.success(), "objdump failed: {}", String::from_utf8_lossy(&dis.stderr));
            let stdout = String::from_utf8_lossy(&dis.stdout);
            let mut total_insns = 0usize;
            let mut fxsave_count = 0usize;
            let mut bad_insns = Vec::new();
            for line in stdout.lines() {
                let Some((addr, rest)) = line.split_once(':') else { continue };
                let addr = addr.trim();
                if addr.is_empty() || !addr.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
                let trimmed = rest.trim();
                if trimmed.is_empty() || trimmed.starts_with('<') { continue; }
                let mut parts = trimmed.split_whitespace();
                let Some(mut m) = parts.next() else { continue };
                if matches!(m, "lock" | "rep" | "repz" | "repnz" | "repe" | "repne" | "data16" | "data32" | "addr32" | "notrack" | "bnd" | "cs" | "ds" | "es" | "fs" | "gs" | "ss") || m.starts_with("rex") {
                    if let Some(next) = parts.next() { m = next; }
                }
                total_insns += 1;
                if m.starts_with("fxsave") || m.starts_with("fxrstor") {
                    fxsave_count += 1;
                    continue;
                }
                // The context switch's other half, as `kernel_verify` admits it.
                if matches!(m, "xsave64" | "xsaveopt64" | "xrstor64" | "xgetbv" | "xsetbv") { continue; }
                let is_vmx = matches!(m, "verr" | "verw" | "vmcall" | "vmlaunch" | "vmresume" | "vmxoff" | "vmxon" | "vmread" | "vmreadq" | "vmwrite" | "vmwriteq" | "vmptrld" | "vmptrst" | "vmclear" | "vmfunc" | "vmrun" | "vmload" | "vmsave" | "vmmcall");
                let forbidden = m.starts_with('f')
                    || m.starts_with("emms") || m.starts_with("ldmxcsr") || m.starts_with("stmxcsr")
                    || m.starts_with("xsave") || m.starts_with("xrstor") || m.starts_with("xgetbv") || m.starts_with("xsetbv")
                    || m.starts_with("lzcnt") || m.starts_with("tzcnt")
                    || (m.starts_with('v') && !is_vmx)
                    || m == "<unknown>" || m == ".byte"
                    || trimmed.contains("%xmm") || trimmed.contains("%ymm") || trimmed.contains("%zmm")
                    || trimmed.contains("%mm") || trimmed.contains("%st");
                if forbidden {
                    bad_insns.push(line.trim().to_owned());
                    if bad_insns.len() >= 16 { break; }
                }
            }
            assert!(total_insns > 100_000, "objdump disassembled unexpectedly few instructions: {total_insns}");
            assert!(fxsave_count >= 2, "expected fxsave64/fxrstor64 in context switch, found {fxsave_count}");
            assert!(bad_insns.is_empty(), "objdump found forbidden SIMD/x87/lzcnt/unknown instructions:\n{}", bad_insns.join("\n"));
            eprintln!("objdump cross-check OK: {total_insns} instructions, 0 SIMD/x87/lzcnt/unknown, {fxsave_count} fxsave/fxrstor");
        }
    }

    let hex: String = artifact.sha256.iter().map(|b| format!("{b:02x}")).collect();
    eprintln!(
        "real x86_64 kernel AOT OK: {} O3 fns, {} asm blocks, elf={} B, image_size={} B, text={} B, entry={:#x}, sha256={hex}",
        artifact.functions_compiled_o3,
        artifact.asm_blocks_assembled,
        artifact.bytes.len(),
        artifact.image_size,
        info.text_bytes,
        info.entry_va,
    );
}

#[test]
fn relax_aot_compiles_real_rk3399_kernel() {
    verify_real_arm64_kernel(Board::Rk3399);
}

#[test]
fn relax_aot_compiles_real_m4_kernel() {
    verify_real_arm64_kernel(Board::M4);
}

#[test]
fn relax_aot_compiles_real_microduck_kernel() {
    verify_real_arm64_kernel(Board::Microduck);
}

#[test]
fn relax_aot_compiles_real_rpi5_kernel() {
    verify_real_arm64_kernel(Board::Rpi5);
}

fn verify_real_arm64_kernel(board: Board) {
    let (s, page_size) = (board.spec(), board.page_size());
    let artifact = compile_and_audit_real_kernel(&s);
    let info = kernel_verify::verify_arm64_kernel_image_for_page_size(&artifact.bytes, page_size)
        .expect("Relax-compiled real ARM64 MakepadOS kernel must pass Image header & 16 KiB alignment verification");
    assert_eq!(info.image_size, artifact.image_size);
    assert_eq!(artifact.image_size % kernel_verify::ARM64_SEGMENT_ALIGN, 0);
    assert!(artifact.image_size <= kernel_verify::KEXEC_MAX_BYTES as u64);
    assert_eq!(artifact.symbols["_head"], kernel_verify::X86_64_KERNEL_LINK_BASE);
    assert_eq!(artifact.symbols["__text_end"] % kernel_verify::ARM64_SEGMENT_ALIGN, 0);
    assert_eq!(artifact.symbols["__rodata_end"] % kernel_verify::ARM64_SEGMENT_ALIGN, 0);
    assert_eq!(artifact.symbols["__bss_start"] % kernel_verify::ARM64_SEGMENT_ALIGN, 0);
    assert!(artifact.functions_compiled_o3 >= 200, "expected full real ARM64 kernel, got {} fns", artifact.functions_compiled_o3);
    assert!(artifact.asm_blocks_assembled >= 60);
    for name in ["mkp_apple_guard_vectors", "mkp_apple_tables", "mkp_apple_secondary_start"] {
        assert_eq!(artifact.symbols.contains_key(name), page_size == 16384, "board boot symbol {name}");
    }
    if page_size == 16384 {
        assert_eq!(kernel_verify::verify_arm64_kernel_image_for_page_size(&artifact.bytes, 4096),
            Err(kernel_verify::KernelVerifyError::Arm64PageSizeMismatch { got: 16384, expected: 4096 }));
    }
    let text_bytes = artifact.symbols["__text_end"] - artifact.link_base;
    let hex: String = artifact.sha256.iter().map(|b| format!("{b:02x}")).collect();
    eprintln!(
        "real {board:?} kernel AOT OK: {} O3 fns, {} asm blocks, Image={} B, image_size={} B, text={} B, sha256={hex}",
        artifact.functions_compiled_o3,
        artifact.asm_blocks_assembled,
        artifact.bytes.len(),
        artifact.image_size,
        text_bytes,
    );
}

fn compile_and_audit_real_kernel(s: &KernelBuildSpec) -> KernelArtifact {
    let arch = s.arch;
    let report = audit_kernel_crate(&Arc::new(crate::Session::default()), s);
    let started = std::time::Instant::now();
    let artifact = compile_kernel_o3(&Arc::new(crate::Session::default()), s);
    eprintln!("{arch:?}: compiled in {} ms", started.elapsed().as_millis());
    if let Err(e) = &artifact { eprintln!("{arch:?} compile: {e}"); }
    eprintln!("{arch:?}: parsed {}, typechecked {}, analysis MIR {}, lowered {}, emitted O3 {}, assembly {} successful / {} failed",
        report.functions_parsed, report.functions_typechecked, report.functions_built_mir, report.functions_lowered, report.functions_emitted_o3,
        report.asm_blocks_assembled, report.asm_blocks_failed);
    for gap in &report.gaps { eprintln!("  {gap}"); }
    for issue in &report.mir_diagnostics { eprintln!("  analysis MIR: {issue}"); }
    assert!(report.functions_parsed > 0, "{arch:?}: no kernel graph parsed: {:?}", report.gaps);
    assert!(report.functions_built_mir > 0 && report.functions_built_mir <= report.functions_typechecked);
    assert!(report.functions_emitted_o3 <= report.functions_lowered);
    assert!(report.functions_emitted_o3 > 0, "{arch:?}: the real kernel audit must reach O3: {:?}", report.gaps);
    assert!(report.gaps.is_empty(), "{arch:?}: real kernel audit must have zero gaps: {:?}", report.gaps);
    artifact.expect("Relax AOT must compile the real MakepadOS kernel")
}

#[test]
fn relax_aot_parallel_matches_serial_bit_exact() {
    // Isolate the environment of each build from the other tests in this process.
    const OUT: &str = "RELAX_TEST_AOT_OUT";
    // One board of each architecture.
    const BUILT: [Board; 2] = [Board::Rk3399, Board::X86];
    if let Some(dir) = std::env::var_os(OUT) {
        for board in BUILT {
            let artifact = compile_kernel_o3(&Arc::new(crate::Session::default()), &board.spec()).unwrap();
            let image = [&artifact.sha256[..], &artifact.bytes].concat();
            std::fs::write(Path::new(&dir).join(format!("{board:?}")), image).unwrap();
        }
        return;
    }

    let build = |serial| {
        let marker = Fixture::new("");
        let dir = marker.0.parent().unwrap();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "aot_kernel_tests::relax_aot_parallel_matches_serial_bit_exact", "--nocapture"]).env(OUT, dir);
        if serial {
            // (and hardly a preparation is kept: they are made again, equal)
            cmd.env("RELAX_AOT_THREADS", "1").env("RELAX_AOT_PREP_MB", "1");
        } else if std::thread::available_parallelism().map_or(1, |n| n.get()) == 1 {
            cmd.env("RELAX_AOT_THREADS", "2");
        } else {
            cmd.env_remove("RELAX_AOT_THREADS");
        }
        let result = crate::test_child::output(&mut cmd);
        assert!(result.status.success(), "serial={serial}: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        BUILT.map(|board| {
            let path = dir.join(format!("{board:?}"));
            let image = std::fs::read(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            image
        })
    };
    let (serial, parallel) = (build(true), build(false));
    for (board, (one, many)) in BUILT.into_iter().zip(serial.iter().zip(&parallel)) {
        assert!(one.len() > 32 && many.len() > 32, "{board:?}: child produced no image");
        assert_eq!(&one[..32], &many[..32], "{board:?}: artifact SHA-256 differs");
        assert!(one[32..] == many[32..], "{board:?}: kernel bytes differ");
        eprintln!("{board:?}: serial and parallel images match, sha256={}", one[..32].iter().map(|b| format!("{b:02x}")).collect::<String>());
    }
}

/// Returns the byte slice of symbol `sym` inside `.text` (up to the next symbol VA or `__text_end`)
/// and its start VA. Works for both ELF64 and flat ARM64 Linux `Image`.
fn symbol_text_slice<'a>(artifact: &'a KernelArtifact, format: KernelFormat, sym: &str) -> (u64, &'a [u8]) {
    let start = artifact.symbols[sym];
    let text_end = artifact.symbols["__text_end"];
    let mut end = text_end;
    for (name, &va) in &artifact.symbols {
        if name.starts_with("__") { continue; }
        if va > start && va < end {
            end = va;
        }
    }
    let slice = match format {
        KernelFormat::Elf64 => elf_read_va(artifact, start, (end - start) as usize),
        KernelFormat::Arm64LinuxImage => {
            let file_end = artifact.link_base + artifact.bytes.len() as u64;
            let clamped = end.min(file_end);
            let off = (start - artifact.link_base) as usize;
            let len = (clamped - start) as usize;
            &artifact.bytes[off..off + len]
        }
    };
    (start, slice)
}

/// Walks an x86_64 integer-only function's machine code at instruction boundaries (stopping at
/// trailing `0x90` alignment padding) and returns `(direct_call_targets, indirect_call_count)`.
fn scan_x86_64_calls(va: u64, code: &[u8]) -> (Vec<u64>, usize) {
    let mut trimmed = code;
    while trimmed.last() == Some(&0x90) {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    let mut direct = Vec::new();
    let mut indirect = 0usize;
    let mut i = 0usize;
    let modrm_extra = |b: &[u8], pos: usize| -> usize {
        if pos >= b.len() { return 0; }
        let modrm = b[pos];
        let md = modrm >> 6;
        let rm = modrm & 7;
        let mut n = 1usize;
        if md != 3 && rm == 4 {
            let sib = *b.get(pos + n).unwrap_or(&0);
            n += 1;
            if md == 0 && (sib & 7) == 5 {
                n += 4;
            }
        }
        match md {
            0 if rm == 5 => n += 4,
            1 => n += 1,
            2 => n += 4,
            _ => {}
        }
        n
    };
    while i < trimmed.len() {
        let mut p = i;
        let mut op_size_16 = false;
        let mut rex_w = false;
        while p < trimmed.len() {
            match trimmed[p] {
                0x66 => { op_size_16 = true; p += 1; }
                0x67 | 0xf0 | 0xf2 | 0xf3 | 0x2e | 0x36 | 0x3e | 0x26 | 0x64 | 0x65 => { p += 1; }
                b if (0x40..=0x4f).contains(&b) => { rex_w = (b & 0x08) != 0; p += 1; break; }
                _ => break,
            }
        }
        if p >= trimmed.len() { break; }
        let op = trimmed[p];
        p += 1;
        let len = match op {
            0xe8 => {
                if p + 4 <= trimmed.len() {
                    let disp = i32::from_le_bytes(trimmed[p..p + 4].try_into().unwrap()) as i64;
                    let next_pc = va + (p + 4) as u64;
                    direct.push(next_pc.wrapping_add_signed(disp));
                }
                p + 4 - i
            }
            0xe9 => p + 4 - i,
            0xeb | 0x70..=0x7f | 0xcd => p + 1 - i,
            0xc3 | 0xc9 | 0x90 | 0x99 | 0x9c | 0x9d | 0xa4..=0xa7 | 0xaa..=0xaf | 0xf4 | 0xfa | 0xfb | 0xfc | 0xfd | 0xcc => p - i,
            0x50..=0x5f => p - i,
            0xb0..=0xb7 => p + 1 - i,
            0xb8..=0xbf => p + (if rex_w { 8 } else if op_size_16 { 2 } else { 4 }) - i,
            0x68 => p + (if op_size_16 { 2 } else { 4 }) - i,
            0x6a => p + 1 - i,
            0x04 | 0x0c | 0x14 | 0x1c | 0x24 | 0x2c | 0x34 | 0x3c | 0xa8 => p + 1 - i,
            0x05 | 0x0d | 0x15 | 0x1d | 0x25 | 0x2d | 0x35 | 0x3d | 0xa9 => p + (if op_size_16 { 2 } else { 4 }) - i,
            0x00..=0x03 | 0x08..=0x0b | 0x10..=0x13 | 0x18..=0x1b | 0x20..=0x23 | 0x28..=0x2b
            | 0x30..=0x33 | 0x38..=0x3b | 0x63 | 0x84..=0x8b | 0x8d | 0x8f | 0xd0..=0xd3 => {
                p + modrm_extra(trimmed, p) - i
            }
            0x6b | 0x80 | 0x83 | 0xc0 | 0xc1 | 0xc6 => p + modrm_extra(trimmed, p) + 1 - i,
            0x69 | 0x81 | 0xc7 => p + modrm_extra(trimmed, p) + (if op_size_16 { 2 } else { 4 }) - i,
            0xf6 => {
                let reg = (trimmed.get(p).copied().unwrap_or(0) >> 3) & 7;
                p + modrm_extra(trimmed, p) + usize::from(reg <= 1) - i
            }
            0xf7 => {
                let reg = (trimmed.get(p).copied().unwrap_or(0) >> 3) & 7;
                p + modrm_extra(trimmed, p) + if reg <= 1 { if op_size_16 { 2 } else { 4 } } else { 0 } - i
            }
            0xfe | 0xff => {
                let reg = (trimmed.get(p).copied().unwrap_or(0) >> 3) & 7;
                if op == 0xff && reg == 2 {
                    indirect += 1;
                }
                p + modrm_extra(trimmed, p) - i
            }
            0x0f => {
                if p >= trimmed.len() { break; }
                let op2 = trimmed[p];
                p += 1;
                match op2 {
                    0x80..=0x8f => p + 4 - i,
                    0x0b | 0x31 | 0xa2 | 0xc8..=0xcf => p - i,
                    0x1f | 0x40..=0x4f | 0x90..=0x9f | 0xa3 | 0xa5 | 0xab | 0xad | 0xaf
                    | 0xb0..=0xb7 | 0xbb..=0xbf | 0xc0 | 0xc1 => {
                        p + modrm_extra(trimmed, p) - i
                    }
                    0xa4 | 0xac | 0xba => p + modrm_extra(trimmed, p) + 1 - i,
                    _ => p + modrm_extra(trimmed, p) - i,
                }
            }
            _ => p - i,
        };
        i += len.max(1);
    }
    (direct, indirect)
}

const SHA256_LZ4_KERNEL_BODY: &str = r##"
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[no_mangle]
#[inline(never)]
pub unsafe extern "C" fn kernel_sha256_compress(state: *mut u32, block: *const u8) {
    let mut w = core::mem::MaybeUninit::<[u32; 64]>::uninit();
    let wp = w.as_mut_ptr() as *mut u32;
    let mut i = 0usize;
    while i < 16 {
        let raw = core::ptr::read_unaligned(block.add(i * 4) as *const [u8; 4]);
        *wp.add(i) = u32::from_be_bytes(raw);
        i = i.wrapping_add(1);
    }
    while i < 64 {
        let w15 = *wp.add(i - 15);
        let w2 = *wp.add(i - 2);
        let w16 = *wp.add(i - 16);
        let w7 = *wp.add(i - 7);
        let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
        let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
        *wp.add(i) = w16.wrapping_add(s0).wrapping_add(w7).wrapping_add(s1);
        i = i.wrapping_add(1);
    }
    let mut a = *state.add(0);
    let mut b = *state.add(1);
    let mut c = *state.add(2);
    let mut d = *state.add(3);
    let mut e = *state.add(4);
    let mut f = *state.add(5);
    let mut g = *state.add(6);
    let mut h = *state.add(7);
    let kp = K.as_ptr();
    let mut r = 0usize;
    while r < 64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(*kp.add(r)).wrapping_add(*wp.add(r));
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
        r = r.wrapping_add(1);
    }
    *state.add(0) = (*state.add(0)).wrapping_add(a);
    *state.add(1) = (*state.add(1)).wrapping_add(b);
    *state.add(2) = (*state.add(2)).wrapping_add(c);
    *state.add(3) = (*state.add(3)).wrapping_add(d);
    *state.add(4) = (*state.add(4)).wrapping_add(e);
    *state.add(5) = (*state.add(5)).wrapping_add(f);
    *state.add(6) = (*state.add(6)).wrapping_add(g);
    *state.add(7) = (*state.add(7)).wrapping_add(h);
}

#[no_mangle]
#[inline(never)]
pub unsafe extern "C" fn kernel_lz4_decode(
    src: *const u8,
    src_len: usize,
    dst: *mut u8,
    dst_cap: usize,
) -> usize {
    core::ptr::write_bytes(dst, 0, dst_cap);
    let mut ip = 0usize;
    let mut op = 0usize;
    while ip < src_len {
        let token = *src.add(ip) as usize;
        ip = ip.wrapping_add(1);
        let mut lit_len = token >> 4;
        if lit_len == 15 {
            while ip < src_len {
                let extra = *src.add(ip) as usize;
                ip = ip.wrapping_add(1);
                lit_len = lit_len.wrapping_add(extra);
                if extra != 255 { break; }
            }
        }
        if ip.wrapping_add(lit_len) > src_len || op.wrapping_add(lit_len) > dst_cap {
            return 0;
        }
        core::ptr::copy_nonoverlapping(src.add(ip), dst.add(op), lit_len);
        ip = ip.wrapping_add(lit_len);
        op = op.wrapping_add(lit_len);
        if ip >= src_len { break; }
        if ip.wrapping_add(2) > src_len { return 0; }
        let offset = (*src.add(ip) as usize) | ((*src.add(ip.wrapping_add(1)) as usize) << 8);
        ip = ip.wrapping_add(2);
        if offset == 0 || offset > op { return 0; }
        let mut match_len = (token & 0x0f).wrapping_add(4);
        if (token & 0x0f) == 15 {
            while ip < src_len {
                let extra = *src.add(ip) as usize;
                ip = ip.wrapping_add(1);
                match_len = match_len.wrapping_add(extra);
                if extra != 255 { break; }
            }
        }
        if op.wrapping_add(match_len) > dst_cap { return 0; }
        let mut m = 0usize;
        while m < match_len {
            *dst.add(op) = *dst.add(op - offset);
            op = op.wrapping_add(1);
            m = m.wrapping_add(1);
        }
    }
    op
}

#[no_mangle]
pub unsafe extern "C" fn rust_entry(state: *mut u32, src: *const u8, src_len: usize, dst: *mut u8, dst_cap: usize) -> usize {
    kernel_sha256_compress(state, src);
    kernel_lz4_decode(src, src_len, dst, dst_cap)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;

fn sha256_lz4_source(arch: KernelArch) -> String {
    let asm_head = match arch {
        KernelArch::Aarch64 => r##"#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .section .head.text, "ax"
    .global _start
_start:
    b boot
    .long 0
    .quad 0
    .quad 0
    .quad 0
    .zero 24
    .long 0x644d5241
    .long 0
    .text
boot:
    bl rust_entry
1:  wfe
    b 1b
"#);
"##,
        KernelArch::X86_64 => r##"#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .text
    .global _start
_start:
    call rust_entry
1:  hlt
    jmp 1b
"#);
"##,
    };
    format!("{asm_head}{SHA256_LZ4_KERNEL_BODY}")
}

#[test]
fn aot_kernel_o3_inlines_sha256_and_lz4_zero_core_calls() {
    let session = Arc::new(crate::Session::default());

    // 1. AArch64: both Arm64LinuxImage and Elf64.
    let arm_src = sha256_lz4_source(KernelArch::Aarch64);
    let arm_fix = Fixture::new(&arm_src);
    let mut arm_img_spec = spec(KernelArch::Aarch64, &arm_fix.0);
    arm_img_spec.format = KernelFormat::Arm64LinuxImage;
    let arm_img = compile_kernel_o3(&session, &arm_img_spec).expect("ARM64 Image compile");
    kernel_verify::verify_arm64_kernel_image(&arm_img.bytes).expect("ARM64 Image must verify");

    let arm_elf_spec = spec(KernelArch::Aarch64, &arm_fix.0);
    let arm_elf = compile_kernel_o3(&session, &arm_elf_spec).expect("ARM64 ELF64 compile");
    assert_eq!(arm_img.symbols, arm_elf.symbols, "ARM64 Image and ELF64 share layout");

    let (sha_va, sha_bytes) = symbol_text_slice(&arm_img, KernelFormat::Arm64LinuxImage, "kernel_sha256_compress");
    let mut sha_bl_targets = Vec::new();
    let mut sha_blr = 0usize;
    for (idx, chunk) in sha_bytes.chunks_exact(4).enumerate() {
        let w = u32::from_le_bytes(chunk.try_into().unwrap());
        if (w >> 26) == 0b100101 {
            let delta = i64::from(((w & 0x03ff_ffff) << 6) as i32 >> 4);
            let target = (sha_va + (idx * 4) as u64).wrapping_add_signed(delta);
            let tname = arm_img.symbols.iter().find(|(_, &v)| v == target).map(|(k, _)| k.as_str()).unwrap_or("?");
            sha_bl_targets.push((target, tname));
        }
        if (w & 0xffff_fc1f) == 0xd63f_0000 { sha_blr += 1; }
    }
    assert!(sha_bl_targets.is_empty(), "ARM64 kernel_sha256_compress must have 0 `bl` calls (VA {sha_va:#x}, {} B): {sha_bl_targets:?}", sha_bytes.len());
    assert_eq!(sha_blr, 0, "ARM64 kernel_sha256_compress must have 0 `blr` calls");
    assert!(sha_bytes.len() < 700, "ARM64 kernel_sha256_compress must be < 700 B, got {} B", sha_bytes.len());

    // Verify dead core helpers (`ptr::add`, `rotate_right`, `wrapping_add`, `from_be_bytes`) were pruned.
    let anon_rust_fns: Vec<&String> = arm_img.symbols.keys()
        .filter(|k| k.starts_with(".Lrust."))
        .collect();
    assert!(anon_rust_fns.len() <= 2,
        "ARM64 inlined core helpers must be pruned from symbols, left: {anon_rust_fns:?}");

    // Verify kernel_lz4_decode calls memcpy/memset via direct `bl` (zero `blr` indirect pool calls).
    let (lz4_va, lz4_bytes) = symbol_text_slice(&arm_img, KernelFormat::Arm64LinuxImage, "kernel_lz4_decode");
    let memcpy_va = arm_img.symbols["memcpy"];
    let memset_va = arm_img.symbols["memset"];
    let mut arm_bl_targets = Vec::new();
    let mut arm_blr_count = 0usize;
    for (idx, chunk) in lz4_bytes.chunks_exact(4).enumerate() {
        let w = u32::from_le_bytes(chunk.try_into().unwrap());
        if (w >> 26) == 0b100101 {
            let delta = i64::from(((w & 0x03ff_ffff) << 6) as i32 >> 4);
            arm_bl_targets.push((lz4_va + (idx * 4) as u64).wrapping_add_signed(delta));
        }
        if (w & 0xffff_fc1f) == 0xd63f_0000 {
            arm_blr_count += 1;
        }
    }
    assert_eq!(arm_blr_count, 0, "ARM64 kernel_lz4_decode must use direct `bl`, never `blr`");
    assert!(arm_bl_targets.contains(&memcpy_va), "ARM64 kernel_lz4_decode must direct-`bl` memcpy ({memcpy_va:#x}), got {arm_bl_targets:x?}");
    assert!(arm_bl_targets.contains(&memset_va), "ARM64 kernel_lz4_decode must direct-`bl` memset ({memset_va:#x}), got {arm_bl_targets:x?}");

    // 2. X86_64: Elf64 with strict no-SIMD verification.
    let x64_src = sha256_lz4_source(KernelArch::X86_64);
    let x64_fix = Fixture::new(&x64_src);
    let x64_elf = compile_kernel_o3(&session, &spec(KernelArch::X86_64, &x64_fix.0)).expect("x86_64 ELF64 compile");
    kernel_verify::verify_x86_64_kernel_elf(&x64_elf.bytes)
        .expect("x86_64 SHA-256/LZ4 O3 kernel must have 0 SIMD/VEX/x87 violations");

    let (x_sha_va, x_sha_bytes) = symbol_text_slice(&x64_elf, KernelFormat::Elf64, "kernel_sha256_compress");
    assert!(x_sha_bytes.len() < 700, "x86_64 kernel_sha256_compress must be < 700 B, got {} B", x_sha_bytes.len());
    let (x_sha_direct, x_sha_indirect) = scan_x86_64_calls(x_sha_va, x_sha_bytes);
    assert!(x_sha_direct.is_empty(), "x86_64 kernel_sha256_compress must have 0 direct `call`s, got {x_sha_direct:x?}");
    assert_eq!(x_sha_indirect, 0, "x86_64 kernel_sha256_compress must have 0 indirect `call`s");

    let x_anon_rust_fns: Vec<&String> = x64_elf.symbols.keys()
        .filter(|k| k.starts_with(".Lrust."))
        .collect();
    assert!(x_anon_rust_fns.len() <= 2,
        "x86_64 inlined core helpers must be pruned from symbols, left: {x_anon_rust_fns:?}");

    let (x_lz4_va, x_lz4_bytes) = symbol_text_slice(&x64_elf, KernelFormat::Elf64, "kernel_lz4_decode");
    let x_memcpy_va = x64_elf.symbols["memcpy"];
    let x_memset_va = x64_elf.symbols["memset"];
    let (x_lz4_direct, x_lz4_indirect) = scan_x86_64_calls(x_lz4_va, x_lz4_bytes);
    assert_eq!(x_lz4_indirect, 0, "x86_64 kernel_lz4_decode must use direct `call rel32`, never indirect `call reg`");
    assert!(x_lz4_direct.contains(&x_memcpy_va), "x86_64 kernel_lz4_decode must direct-call memcpy ({x_memcpy_va:#x}), got {x_lz4_direct:x?}");
    assert!(x_lz4_direct.contains(&x_memset_va), "x86_64 kernel_lz4_decode must direct-call memset ({x_memset_va:#x}), got {x_lz4_direct:x?}");

    eprintln!(
        "Slice 5 SHA256/LZ4 O3 OK: ARM64 sha256={} B (0 calls, {} fns total), x86_64 sha256={} B (0 calls, {} fns total)",
        sha_bytes.len(), arm_img.functions_compiled_o3, x_sha_bytes.len(), x64_elf.functions_compiled_o3,
    );
}

#[test]
fn aot_kernel_o3_stage1_stage2_sha256_bit_exact() {
    for (arch, format) in [
        (KernelArch::Aarch64, KernelFormat::Arm64LinuxImage),
        (KernelArch::Aarch64, KernelFormat::Elf64),
        (KernelArch::X86_64, KernelFormat::Elf64),
    ] {
        let src = sha256_lz4_source(arch);
        let fix = Fixture::new(&src);
        let mut s = spec(arch, &fix.0);
        s.format = format;
        let a = compile_kernel_o3(&Arc::new(crate::Session::default()), &s).unwrap();
        let b = compile_kernel_o3(&Arc::new(crate::Session::default()), &s).unwrap();
        assert_eq!(a.sha256, b.sha256, "{arch:?}/{format:?}: repeated O3 compilations must produce bit-exact SHA-256");
        assert_eq!(a.bytes, b.bytes, "{arch:?}/{format:?}: repeated O3 compilations must produce identical bytes");
        assert_eq!(a.symbols, b.symbols, "{arch:?}/{format:?}: repeated O3 compilations must produce identical symbol tables");
    }
}

#[test]
fn aot_kernel_o3_preserves_special_link_sections_and_naked() {
    let arm_src = r##"
#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .section .head.text, "ax"
    .global _start
_start:
    b early_boot
    .long 0
    .quad 0
    .quad 0
    .quad 0
    .zero 24
    .long 0x644d5241
    .long 0
"#);

#[inline]
fn tiny_helper(x: u64) -> u64 {
    x.wrapping_mul(3).wrapping_add(7)
}

#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn early_boot(x: u64) -> u64 {
    let y = tiny_helper(x);
    normal_caller(y)
}

#[no_mangle]
#[link_section = ".text.vectors"]
pub fn vector_stub(x: u64) -> u64 {
    x ^ 0x55aa
}

#[unsafe(naked)]
#[no_mangle]
pub unsafe extern "C" fn naked_trampoline() -> u64 {
    core::arch::naked_asm!(
        "mov x0, #42",
        "ret",
    )
}

#[no_mangle]
pub unsafe extern "C" fn normal_caller(x: u64) -> u64 {
    vector_stub(x) ^ naked_trampoline()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;

    let x64_src = r##"
#![no_std]
#![no_main]
core::arch::global_asm!(r#"
    .section .text._start, "ax"
    .global _start
_start:
    call early_boot
1:  hlt
    jmp 1b
"#);

#[inline]
fn tiny_helper(x: u64) -> u64 {
    x.wrapping_mul(3).wrapping_add(7)
}

#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn early_boot(x: u64) -> u64 {
    let y = tiny_helper(x);
    normal_caller(y)
}

#[no_mangle]
#[link_section = ".text.vectors"]
pub fn vector_stub(x: u64) -> u64 {
    x ^ 0x55aa
}

#[unsafe(naked)]
#[no_mangle]
pub unsafe extern "C" fn naked_trampoline() -> u64 {
    core::arch::naked_asm!(
        "mov eax, 42",
        "ret",
    )
}

#[no_mangle]
pub unsafe extern "C" fn normal_caller(x: u64) -> u64 {
    vector_stub(x) ^ naked_trampoline()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
"##;

    let session = Arc::new(crate::Session::default());

    // 1. ARM64 Linux Image
    let arm_fix = Fixture::new(arm_src);
    let mut arm_s = spec(KernelArch::Aarch64, &arm_fix.0);
    arm_s.format = KernelFormat::Arm64LinuxImage;
    let arm = compile_kernel_o3(&session, &arm_s).unwrap();
    kernel_verify::verify_arm64_kernel_image(&arm.bytes).unwrap();
    fn sec<'a>(a: &'a KernelArtifact, name: &str) -> &'a SectionSummary {
        a.sections.iter().find(|s| s.name == name).unwrap()
    }
    let arm_head = sec(&arm, ".head.text");
    let arm_start = sec(&arm, ".text._start");
    let arm_vecs = sec(&arm, ".text.vectors");
    let arm_text = sec(&arm, ".text");
    assert!(arm_head.size >= 64 && arm_head.address == arm.link_base);
    assert!(arm_start.size > 0 && arm_start.address >= arm_head.address + arm_head.size);
    assert!(arm_vecs.size > 0 && arm_vecs.address % 2048 == 0 && arm_vecs.address >= arm_start.address + arm_start.size);
    assert!(arm_text.size > 0 && arm_text.address >= arm_vecs.address + arm_vecs.size);
    assert!(arm.symbols["early_boot"] >= arm_start.address && arm.symbols["early_boot"] < arm_start.address + arm_start.size);
    assert!(arm.symbols["vector_stub"] >= arm_vecs.address && arm.symbols["vector_stub"] < arm_vecs.address + arm_vecs.size);
    assert!(arm.symbols["normal_caller"] >= arm_text.address && arm.symbols["normal_caller"] < arm_text.address + arm_text.size);
    // Verify naked_trampoline emitted exact raw instructions (`mov x0, #42; ret` = 0xd280_0540, 0xd65f_03c0).
    let (_, arm_naked) = symbol_text_slice(&arm, KernelFormat::Arm64LinuxImage, "naked_trampoline");
    assert_eq!(u32_at(arm_naked, 0), 0xd280_0540, "ARM64 naked fn must begin with exact `mov x0, #42` (no prologue)");
    assert_eq!(u32_at(arm_naked, 4), 0xd65f_03c0, "ARM64 naked fn must end with exact `ret`");
    // Verify normal_caller did NOT inline vector_stub or naked_trampoline (both remain direct `bl` calls).
    let (nc_va, nc_bytes) = symbol_text_slice(&arm, KernelFormat::Arm64LinuxImage, "normal_caller");
    let mut nc_targets = Vec::new();
    for (idx, chunk) in nc_bytes.chunks_exact(4).enumerate() {
        let w = u32::from_le_bytes(chunk.try_into().unwrap());
        if (w >> 26) == 0b100101 {
            let delta = i64::from(((w & 0x03ff_ffff) << 6) as i32 >> 4);
            nc_targets.push((nc_va + (idx * 4) as u64).wrapping_add_signed(delta));
        }
    }
    assert!(nc_targets.contains(&arm.symbols["vector_stub"]), "normal_caller must keep call to .text.vectors fn");
    assert!(nc_targets.contains(&arm.symbols["naked_trampoline"]), "normal_caller must keep call to #[naked] fn");
    // Verify tiny_helper was inlined into early_boot and pruned!
    let arm_anon: Vec<_> = arm.symbols.keys().filter(|k| k.starts_with(".Lrust.")).collect();
    assert!(arm_anon.len() <= 1, "tiny_helper should be inlined into .text._start and pruned, left: {arm_anon:?}");

    // 2. X86_64 Elf64
    let x64_fix = Fixture::new(x64_src);
    let x64 = compile_kernel_o3(&session, &spec(KernelArch::X86_64, &x64_fix.0)).unwrap();
    kernel_verify::verify_x86_64_kernel_elf(&x64.bytes).unwrap();
    let x_start = sec(&x64, ".text._start");
    let x_vecs = sec(&x64, ".text.vectors");
    let x_text = sec(&x64, ".text");
    assert!(x_start.size > 0 && x_start.address == x64.link_base);
    assert!(x_vecs.size > 0 && x_vecs.address >= x_start.address + x_start.size);
    assert!(x_text.size > 0 && x_text.address >= x_vecs.address + x_vecs.size);
    assert!(x64.symbols["early_boot"] >= x_start.address && x64.symbols["early_boot"] < x_start.address + x_start.size);
    assert!(x64.symbols["vector_stub"] >= x_vecs.address && x64.symbols["vector_stub"] < x_vecs.address + x_vecs.size);
    assert!(x64.symbols["normal_caller"] >= x_text.address && x64.symbols["normal_caller"] < x_text.address + x_text.size);
    // Verify naked_trampoline emitted exact raw bytes (`mov eax, 42; ret` = b8 2a 00 00 00 c3).
    let (_, x_naked) = symbol_text_slice(&x64, KernelFormat::Elf64, "naked_trampoline");
    assert_eq!(&x_naked[..6], &[0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3], "x86_64 naked fn must emit exact raw bytes");
    // Verify normal_caller retained direct `call rel32` to both vector_stub and naked_trampoline.
    let (x_nc_va, x_nc_bytes) = symbol_text_slice(&x64, KernelFormat::Elf64, "normal_caller");
    let (x_nc_direct, _) = scan_x86_64_calls(x_nc_va, x_nc_bytes);
    assert!(x_nc_direct.contains(&x64.symbols["vector_stub"]), "x86_64 normal_caller must keep call to .text.vectors fn");
    assert!(x_nc_direct.contains(&x64.symbols["naked_trampoline"]), "x86_64 normal_caller must keep call to #[naked] fn");
    let x_anon: Vec<_> = x64.symbols.keys().filter(|k| k.starts_with(".Lrust.")).collect();
    assert!(x_anon.len() <= 1, "x86_64 tiny_helper should be inlined into .text._start and pruned, left: {x_anon:?}");
}
