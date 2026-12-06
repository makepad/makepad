//! Compile target Rust source all the way through the linker, without executing foreign code.
use crate::aot_kernel::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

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

#[test]
fn aot_kernel_audit_reports_makepados_kernel_status() {
    let os = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../os/makepad_os");
    for arch in [KernelArch::Aarch64, KernelArch::X86_64] {
        let mut s = spec(arch, &os.join("kernel/src/main.rs"));
        s.root_crate_name = "makepad_os_kernel".into();
        s.alloc_root = Some(concat!(env!("CARGO_MANIFEST_DIR"), "/std/alloc/lib.rs").into());
        if arch == KernelArch::Aarch64 { s.entry_symbol = "_head".into(); }
        let dep = |name: &str, directory: &str, deps: Vec<String>| KernelDep {
            name: name.into(), root: os.join(directory).join("src/lib.rs").to_str().unwrap().into(),
            edition: 2021, deps,
        };
        s.deps.push(dep("makepad_os_core", "core", vec![]));
        if arch == KernelArch::Aarch64 {
            for (name, dir) in [("makepad_os_rk3399_soc", "rk3399_soc"), ("rk3399_display", "rk3399_display"),
                ("dho900_input", "dho900_input"), ("rk3399_pcie_xdma", "rk3399_pcie_xdma"), ("dho900_fpga", "dho900_fpga")] {
                s.deps.push(dep(name, &format!("drivers/{dir}"), vec!["makepad_os_core".into()]));
            }
        }
        let report = audit_kernel_crate(&Arc::new(crate::Session::default()), &s);
        eprintln!("{arch:?}: parsed {}, typechecked {}, analysis MIR {}, lowered {}, emitted O3 {}, assembly {} successful / {} failed",
            report.functions_parsed, report.functions_typechecked, report.functions_built_mir, report.functions_lowered, report.functions_emitted_o3,
            report.asm_blocks_assembled, report.asm_blocks_failed);
        for gap in &report.gaps { eprintln!("  {gap}"); }
        for issue in &report.mir_diagnostics { eprintln!("  analysis MIR: {issue}"); }
        assert!(report.functions_parsed > 0, "{arch:?}: no kernel graph parsed: {:?}", report.gaps);
        assert!(report.functions_built_mir > 0 && report.functions_built_mir <= report.functions_typechecked);
        assert!(report.functions_emitted_o3 <= report.functions_lowered);
        assert!(report.functions_emitted_o3 > 0, "{arch:?}: the real kernel audit must reach O3: {:?}", report.gaps);
    }
}
