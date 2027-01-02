//! Hosted x64 objects are linkable on any build host. Linux also runs the
//! very same linked bytes in two live mappings with separate RELRO pages.
#![cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]

use relax_backend::{asm::FixKind, rir::*, x64::{self, PicObject, PicOptions}};
use relax_session::Options;
use std::collections::BTreeMap;

const WORD: Mem = Mem::Int(8, false);
const DATA: usize = 4096;
const LOCAL: u32 = 0;
const IMPORT: u32 = 1;
const GOT: u32 = 2;
const FOREIGN: u32 = 3;
const TLS: u32 = 4;
const ACCESSOR: u32 = 5;

fn block(f: &mut Func, insts: Vec<Inst>, term: Term) {
    let bi = f.block() as usize;
    f.blocks.at_mut(bi).set_insts(insts, 0);
    f.blocks[bi].term = term;
}

fn compile(f: &Func) -> PicObject {
    let got = [None, Some(Sym::new(GOT))];
    let pic = PicOptions { got: &got, tls_accessor: Some(Sym::new(ACCESSOR)), ..Default::default() };
    let obj = x64::compile_hosted_pic(&Options::default(), f, pic, None).unwrap();
    let c = &obj.body;
    assert!(c.text_len as usize <= obj.code_len && obj.code_len <= split_unwind_info(&c.code).code_len);
    for r in &c.relocs {
        let at = r.at as usize;
        match r.kind {
            RelocKind::Note => continue,
            RelocKind::X64Branch32 => assert!(matches!(c.code[at - 1], 0xe8 | 0xe9)),
            RelocKind::X64Rel32 => {
                let op = if r.target == Reloc::Sym(Sym::new(GOT)) { 0x8b } else { 0x8d };
                assert_eq!(c.code[at - 2], op, "{r:?}");
                assert_eq!(c.code[at - 1] & 0xc7, 5);
            }
            _ => panic!("{} emitted {r:?}", f.name()),
        }
        assert!(at + 4 <= c.text_len as usize);
        assert_eq!(&c.code[at..at + 4], &[0; 4]);
    }
    obj
}

fn unary(name: &str) -> (Func, VReg) {
    let mut f = Func::new(name.into(), 0);
    let x = f.vreg(Cls::I);
    f.params.push(x.into());
    f.push_ret(Cls::I);
    (f, x)
}

fn recursion() -> PicObject {
    let (mut f, n) = unary("sum");
    let (prev, r, sum) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    block(&mut f, vec![], Term::Branch(n, 2, 1));
    block(&mut f, vec![], Term::Ret1(n));
    let call = f.ops.call(Callee::Fn(0), [prev], [r]);
    block(&mut f, vec![
        Inst::IBinI(IOp::Sub, U64, prev, n, 1),
        call,
        Inst::IBin(IOp::Add, U64, sum, n, r),
    ], Term::Ret1(sum));
    let obj = compile(&f);
    let c = &obj.body;
    assert_eq!(c.relocs.len(), 1);
    assert_eq!(c.relocs[0].target, Reloc::Call(0));
    assert_eq!(c.code[c.relocs[0].at as usize - 1], 0xe8);
    // the way out without a call has no frame; the one with the call makes and drops its own
    let text = &c.code[..c.text_len as usize];
    let count = |bytes: &[u8]| text.windows(bytes.len()).filter(|w| *w == bytes).count();
    assert!(!text.starts_with(&[0x55]));
    assert_eq!((count(&[0x55, 0x48, 0x89, 0xe5]), count(&[0x5d, 0xc3])), (1, 1));
    obj
}

fn caller(indirect: bool) -> PicObject {
    let (mut f, x) = unary("caller");
    let r = f.vreg(Cls::I);
    if indirect {
        let (p, y) = (f.vreg(Cls::I), f.vreg(Cls::I));
        let call1 = f.ops.call(Callee::Indirect(p), [x], [r]);
        block(&mut f, vec![
            Inst::FnAddr(p, 0),
            call1,
            Inst::IBinI(IOp::Add, U64, y, r, 7),
        ], Term::Ret1(y));
    } else {
        let call2 = f.ops.call(Callee::Fn(0), [x], [r]);
        block(&mut f, vec![call2], Term::Ret1(r));
    }
    let obj = compile(&f);
    let c = &obj.body;
    assert_eq!(c.relocs.len(), 1);
    if indirect {
        assert_eq!(c.relocs[0].target, Reloc::Thunk(0));
        assert!(c.code.windows(3).any(|w| w == [0x41, 0xff, 0xd3]));
    } else {
        assert_eq!(c.relocs[0].target, Reloc::Call(0));
        assert_eq!(c.code[c.relocs[0].at as usize - 1], 0xe9);
    }
    obj
}

fn loads(tls: bool) -> Func {
    let mut f = Func::new("loads".into(), 0);
    f.push_ret(Cls::I);
    let (a, b, x, y, sum) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (first, second) = if tls {
        (Inst::TlsAddr(a, Sym::new(TLS)), Inst::TlsStatic(b, Sym::new(TLS).plus(8)))
    } else {
        (Inst::Addr(a, Sym::new(LOCAL).plus(-8)), Inst::Addr(b, Sym::new(IMPORT).plus(8)))
    };
    block(&mut f, vec![
        first, Inst::Load(WORD, x, a, 0), second, Inst::Load(WORD, y, b, 0),
        Inst::IBin(IOp::Add, U64, sum, x, y),
    ], Term::Ret1(sum));
    f
}

fn switch(min: i64, targets: &[u32], backwards: bool) -> PicObject {
    let (mut f, key) = unary("switch");
    let table = SwitchTable::new(min, targets.to_vec(), 5);
    let term = Term::Switch(key, f.ops.new_switch(table));
    block(&mut f, vec![], if backwards { Term::Jump(6) } else { term.clone() });
    for k in 1..=5 {
        let v = f.vreg(Cls::I);
        block(&mut f, vec![Inst::Iconst(v, 10 * k)], Term::Ret1(v));
    }
    if backwards { block(&mut f, vec![], term); }
    let obj = compile(&f);
    let c = &obj.body;
    assert!(c.relocs.is_empty());
    let dispatch = [0x4d, 0x01, 0xda, 0x41, 0xff, 0xe2]; // add r10, r11; jmp r10
    let start = c.code.windows(dispatch.len()).position(|w| w == dispatch).unwrap() + dispatch.len();
    let mut offsets = BTreeMap::new();
    let table = &c.code[start..start + targets.len() * 4];
    for (&target, bytes) in targets.iter().zip(table.chunks_exact(4)) {
        let disp = i32::from_le_bytes(bytes.try_into().unwrap());
        assert_eq!(disp < 0, backwards);
        assert!((0..i64::from(c.text_len)).contains(&(start as i64 + i64::from(disp))));
        assert_eq!(*offsets.entry(target).or_insert(disp), disp);
    }
    assert_eq!(offsets.len(), if targets.contains(&5) { 5 } else { 4 });
    obj
}

fn literal(class: Cls) -> PicObject {
    let mut f = Func::new("literal".into(), 0);
    let v = f.vreg(class);
    let (insts, result, bytes) = match class {
        Cls::F32 => (vec![Inst::Fconst(v, 1.25f32.to_bits() as u64, false)], vec![v], 1.25f32.to_le_bytes().to_vec()),
        Cls::F64 => (vec![Inst::Fconst(v, (-7.5f64).to_bits(), true)], vec![v], (-7.5f64).to_le_bytes().to_vec()),
        Cls::V128 => {
            let ptr = f.vreg(Cls::I);
            f.params.push(ptr.into());
            (vec![Inst::VConst(v, 0x12345678), Inst::VStore(ptr, 0, v)], vec![], 0x12345678u32.to_le_bytes().repeat(4))
        }
        _ => unreachable!(),
    };
    if !result.is_empty() { f.push_ret(class); }
    let ret = f.ops.ret(result);
    block(&mut f, insts, ret);
    let obj = compile(&f);
    assert_eq!(obj.code_align, bytes.len());
    let pool = (obj.body.text_len as usize).next_multiple_of(obj.code_align);
    assert_eq!(&obj.body.code[pool..obj.code_len], bytes);
    obj
}

// A memory-class result takes the hidden first integer register. Both the
// integer and SSE argument lists also cross their register limits.
fn foreign() -> PicObject {
    let mut f = Func::new("foreign".into(), 0);
    let out = f.vreg(Cls::I);
    f.params.push(out.into());
    let sig = CSig { conv: CConv::SysV64, args: vec![], n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false,
        ret: Some(CAgg { size: 24, align: 8, fields: vec![(0, WORD), (8, Mem::F64), (16, WORD)] }) };
    f.aux_mut().cabi = Some(Box::new(sig.clone()));
    let mut callee = sig;
    let mut args = vec![out];
    let mut insts = vec![];
    for k in 1..=8 {
        let x = f.vreg(Cls::I);
        insts.push(Inst::Iconst(x, k));
        args.push(x);
        callee.args.push(CArg::Scalar(WORD));
    }
    for k in 1..=10 {
        let x = f.vreg(Cls::F64);
        insts.push(Inst::Fconst(x, (k as f64 + 0.5).to_bits(), true));
        args.push(x);
        callee.args.push(CArg::Scalar(Mem::F64));
    }
    let sig = f.ops.new_csig(callee);
    insts.push(f.ops.call(Callee::CHost(Sym::new(FOREIGN), sig), args, []));
    block(&mut f, insts, Term::Ret0);
    let obj = compile(&f);
    assert_eq!(obj.body.relocs.len(), 1);
    assert_eq!(obj.body.relocs[0].kind, RelocKind::X64Branch32);
    assert_eq!(obj.body.relocs[0].target, Reloc::Sym(Sym::new(FOREIGN)));
    let mut host = f.clone();
    host.aux_mut().cabi.as_mut().unwrap().conv = CConv::Host;
    let last = host.blocks.insts(0).len() - 1;
    host.ops.edit_csig(&mut host.blocks.inst_mut(0, last), |sig| { sig.conv = CConv::Host; Ok::<_, ()>(()) }).unwrap();
    assert_eq!(compile(&host).body.code, obj.body.code);
    obj
}

const DENSE: &[u32] = &[1, 2, 3, 4, 1];
const SPARSE: &[u32] = &[4, 5, 5, 5, 1, 5, 5, 5, 5, 2, 5, 5, 3];
const HIGH: i64 = i64::MAX - 12;

#[test]
fn x64_pic_relative_objects() {
    let (mut accessor, desc) = unary("tls_accessor");
    let ptr = accessor.vreg(Cls::I);
    block(&mut accessor, vec![Inst::IBinI(IOp::Add, U64, ptr, desc, 8)], Term::Ret1(ptr));
    let mut baseline = loads(false);
    baseline.set_baseline(true);
    let objects = [
        ("sum", recursion()), ("tail", caller(false)), ("callback", caller(true)),
        ("loads", compile(&baseline)), ("accessor", compile(&accessor)), ("tls", compile(&loads(true))),
        ("dense", switch(-2, DENSE, false)), ("sparse", switch(HIGH, SPARSE, true)),
        ("single", literal(Cls::F32)), ("double", literal(Cls::F64)), ("vector", literal(Cls::V128)),
        ("foreign", foreign()),
    ];
    let mut at = BTreeMap::new();
    let mut text = vec![];
    for (name, obj) in &objects {
        text.resize(text.len().next_multiple_of(obj.code_align), 0xcc);
        at.insert(*name, text.len());
        text.extend_from_slice(&obj.body.code[..obj.code_len]);
    }
    // Local PLT entry: jmp [rip + disp32] through the first RELRO word.
    let plt = text.len();
    text.extend_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
    assert!(text.len() <= DATA);
    let linked = |base: u64| {
        let mut bytes = text.clone();
        patch_resolved(&mut bytes, base, &[((plt + 2) as u32, RelocKind::X64Rel32, base + DATA as u64)]).unwrap();
        for (name, obj) in &objects {
            let start = at[name];
            link(&mut bytes[start..start + obj.code_len], base + start as u64, &obj.body.relocs, &|r| {
                let offset = match r {
                    Reloc::Call(0) | Reloc::Thunk(0) => at["sum"],
                    Reloc::Sym(s) => {
                        let sym = match s.id {
                            LOCAL => DATA + 24,
                            GOT => DATA + 8,
                            FOREIGN => plt,
                            TLS => DATA + 24,
                            ACCESSOR => at["accessor"],
                            _ => panic!("unresolved symbol {s:?}"),
                        };
                        sym.wrapping_add_signed(s.off as isize)
                    }
                    _ => panic!("unexpected target {r:?}"),
                };
                base + offset as u64
            }).unwrap();
        }
        bytes
    };
    let bytes = linked(0);
    assert_eq!(bytes, linked(0x7000_0000_0000));
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    native::run_twice(&bytes, &at);
}

#[test]
fn x64_pic_compact_leaf_and_profiled_loop() {
    let mut zero = Func::new("zero".into(), 0);
    let z = zero.vreg(Cls::I);
    zero.push_ret(Cls::I);
    block(&mut zero, vec![Inst::Iconst(z, 0)], Term::Ret1(z));
    let leaf = compile(&zero);
    assert_eq!(leaf.code_align, 1);
    assert_eq!(&leaf.body.code[..leaf.code_len], &[0x31, 0xc0, 0xc3]);

    let (mut f, n) = unary("loop");
    block(&mut f, vec![], Term::Jump(1));
    block(&mut f, vec![Inst::IBinI(IOp::Sub, U64, n, n, 1)], Term::Branch(n, 1, 2));
    block(&mut f, vec![], Term::Ret1(n));
    let emit = |align_loops| x64::compile_hosted_pic(&Options::default(), &f,
        PicOptions { align_loops, ..Default::default() }, Some(&[0.01, 1., 0.01])).unwrap();
    let (small, aligned) = (emit(false), emit(true));
    assert_eq!((small.code_align, aligned.code_align), (1, 16));
    assert!(small.code_len < aligned.code_len);
    for obj in [small, aligned] {
        let text = &obj.body.code[..obj.code_len];
        let back = text.windows(2).position(|w| w[0] == 0x75 && w[1] >= 128).unwrap();
        let head = (back + 2).wrapping_add_signed(text[back + 1] as i8 as isize);
        assert!(head < back);
        assert_eq!(head % obj.code_align, 0);
    }
}

#[test]
fn x64_pic_packed_masks_and_scalar_pool() {
    let mut f = Func::new("sign".into(), 0);
    let (x, y, z) = (f.vreg(Cls::F32), f.vreg(Cls::F32), f.vreg(Cls::F32));
    f.params.push(x.into());
    f.push_ret(Cls::F32);
    let c = f.vreg(Cls::F32);
    block(&mut f, vec![
        Inst::FUnary(FUn::Neg, false, y, x),
        Inst::Fconst(c, 2.5f32.to_bits() as u64, false),
        Inst::FBin(FOp::Add, false, z, y, c),
    ], Term::Ret1(z));
    for avx in [false, true] {
        let mut options = Options::default();
        options.cpu.avx = avx;
        let obj = x64::compile_hosted_pic(&options, &f, PicOptions::default(), None).unwrap();
        let start = (obj.body.text_len as usize).next_multiple_of(16);
        assert_eq!(obj.code_align, 16);
        assert_eq!(&obj.body.code[start..start + 16], &(1u128 << 31).to_le_bytes());
        assert_eq!(&obj.body.code[start + 16..obj.code_len], &2.5f32.to_le_bytes());
        assert!(obj.body.relocs.is_empty());
    }
}

#[test]
fn x64_pic_asm_and_unsupported_inputs() {
    let emit = |f: &Func| x64::compile_hosted_pic(&Options::default(), f, PicOptions::default(), None);
    assert!(emit(&loads(true)).is_err());
    let mut f = Func::new("asm".into(), 0);
    let mut asm = AsmBlock::opaque(vec![]);
    asm.code = vec![0xe8, 0, 0, 0, 0, 0x48, 0x8d, 0x05, 0, 0, 0, 0];
    asm.fixups = vec![(1, FixKind::X64Branch32, Sym::new(FOREIGN)), (8, FixKind::X64Rel32 { tail: 0 }, Sym::new(LOCAL))];
    let asm = f.ops.new_asm(asm);
    let call = f.ops.call(Callee::Asm(asm), [], []);
    block(&mut f, vec![call], Term::Ret0);
    let obj = compile(&f);
    assert_eq!(obj.body.relocs.iter().map(|r| r.kind).collect::<Vec<_>>(), [RelocKind::X64Branch32, RelocKind::X64Rel32]);
    let got = [Some(Sym::new(GOT))];
    assert!(x64::compile_hosted_pic(&Options::default(), &f, PicOptions { got: &got, ..Default::default() }, None).is_err());
    for kind in [FixKind::Abs32, FixKind::Abs64] {
        let asm = f.ops.new_asm(AsmBlock { fixups: vec![(0, kind, Sym::new(LOCAL))], ..f.ops.asm(asm).clone() });
        f.ops.set_callee(&mut *f.blocks.inst_mut(0, 0), Callee::Asm(asm));
        assert!(emit(&f).is_err());
    }
    f.blocks.at_mut(0).set(0, Inst::Coverage(f.ops.new_coverage(0, 1, Sym::new(TLS))));
    assert!(emit(&f).is_err());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod native {
    use super::*;
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Debug, PartialEq)]
    struct Answer(u64, f64, u64);

    extern "C" fn foreign(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64, g: u64, h: u64,
        i: f64, j: f64, k: f64, l: f64, m: f64, n: f64, o: f64, p: f64, q: f64, r: f64) -> Answer {
        Answer(a + 2*b + 3*c + 4*d + 5*e + 6*f + 7*g + 8*h,
            i + 2.*j + 3.*k + 4.*l + 5.*m + 6.*n + 7.*o + 8.*p + 9.*q + 10.*r, h + r as u64)
    }

    extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    struct Mapping(*mut u8);

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: this is the single owner of both mapped pages.
            unsafe { munmap(self.0.cast(), 2 * DATA); }
        }
    }

    fn map(text: &[u8]) -> Mapping {
        const READ: i32 = 1;
        const WRITE: i32 = 2;
        const EXEC: i32 = 4;
        const PRIVATE_ANON: i32 = 0x22;
        static WORDS: [u64; 2] = [100, 19];
        assert!(text.len() <= DATA);
        // SAFETY: Linux x86-64 uses 4 KiB pages. The OS chooses a fresh range.
        // Fill it while RW, then publish disjoint RX code and read-only data.
        unsafe {
            let p = mmap(std::ptr::null_mut(), 2 * DATA, READ | WRITE, PRIVATE_ANON, -1, 0);
            assert_ne!(p as isize, -1);
            let image = Mapping(p.cast());
            std::ptr::copy_nonoverlapping(text.as_ptr(), image.0, text.len());
            let data = image.0.add(DATA);
            let words = [foreign as *const () as u64, WORDS.as_ptr() as u64, 23, 0, 31, 42];
            std::ptr::copy_nonoverlapping(words.as_ptr(), data.cast(), words.len());
            assert_eq!(mprotect(p, DATA, READ | EXEC), 0);
            assert_eq!(mprotect(data.cast(), DATA, READ), 0);
            image
        }
    }

    pub(super) fn run_twice(text: &[u8], at: &BTreeMap<&str, usize>) {
        let images = [map(text), map(text)];
        assert!((images[0].0 as usize).abs_diff(images[1].0 as usize) >= 2 * DATA);
        for image in images {
            // SAFETY: all entries were linked inside the live RX mapping. Each
            // signature matches the corresponding RIR parameters and returns.
            unsafe {
                let entry = |name: &str| image.0.add(at[name]);
                let unary = |name| std::mem::transmute::<*mut u8, extern "C" fn(i64) -> i64>(entry(name));
                assert_eq!(unary("sum")(10), 55);
                assert_eq!(unary("tail")(10), 55);
                assert_eq!(unary("callback")(10), 62);
                for (name, min, cases) in [("dense", -2i64, DENSE), ("sparse", HIGH, SPARSE)] {
                    for delta in -1..=cases.len() as i64 {
                        let key = min.wrapping_add(delta);
                        let expected = *cases.get(delta as usize).unwrap_or(&5);
                        assert_eq!(unary(name)(key), i64::from(expected) * 10, "{name}({key})");
                    }
                    assert_eq!(unary(name)(i64::MIN), 50);
                }
                let loads: extern "C" fn() -> u64 = std::mem::transmute(entry("loads"));
                let tls: extern "C" fn() -> u64 = std::mem::transmute(entry("tls"));
                let single: extern "C" fn() -> f32 = std::mem::transmute(entry("single"));
                let double: extern "C" fn() -> f64 = std::mem::transmute(entry("double"));
                let vector: extern "C" fn(*mut u32) = std::mem::transmute(entry("vector"));
                let foreign: extern "C" fn() -> Answer = std::mem::transmute(entry("foreign"));
                assert_eq!(loads(), 42);
                assert_eq!(tls(), 73);
                assert_eq!(single(), 1.25);
                assert_eq!(double(), -7.5);
                let mut lanes = [0; 4];
                vector(lanes.as_mut_ptr());
                assert_eq!(lanes, [0x12345678; 4]);
                assert_eq!(foreign(), Answer(204, 412.5, 18));
                assert_eq!(std::slice::from_raw_parts(image.0, text.len()), text);
            }
        }
    }
}
