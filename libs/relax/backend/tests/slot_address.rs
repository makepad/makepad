//! A stack slot's address plus a constant, read only as a memory base or a copy's end, takes no
//! register (the access is [frame + constant]): copies of every piece size between slots and
//! memory, at odd offsets, across a call, give the same bytes with it on and off
//! (`-slotbase`), and a sum that is also read as a value keeps working.
#![cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
use relax_backend::{exec::Code, regalloc, rir::*};

#[cfg(target_arch = "x86_64")]
fn options() -> relax_session::Options {
    let mut o = relax_session::Options::default();
    o.cpu = relax_backend::x64::detect_cpu(&o);
    o
}
#[cfg(target_arch = "aarch64")]
fn options() -> relax_session::Options {
    relax_session::Options::default()
}

#[cfg(target_arch = "x86_64")]
fn compile(o: &relax_session::Options, f: &Func) -> Vec<u8> {
    let env = relax_backend::x64::Env::standalone(true);
    let c = relax_backend::x64::compile(o, f, &env).unwrap();
    c.code[..c.text_len as usize].to_vec()
}
#[cfg(target_arch = "aarch64")]
fn compile(o: &relax_session::Options, f: &Func) -> Vec<u8> {
    let env = relax_backend::arm64::Env::standalone(true);
    let c = relax_backend::arm64::compile(o, f, &env).unwrap();
    c.code[..c.text_len as usize].to_vec()
}

const U: IntTy = IntTy { bits: 64, signed: false };
/// bytes of the input, of the output and of each slot
const N: usize = 1024;

/// (source offset, destination offset, bytes): every tail (1, 2, 4, 8), the 16 / 32 byte moves,
/// the 256 byte boundary of the arm64 loop form and the 512 byte one of x64's string move
const COPIES: [(i64, i64, u32); 14] = [(1, 3, 1), (7, 9, 3), (13, 17, 7), (24, 40, 8), (33, 31, 15), (8, 8, 16), (5, 6, 31), (64, 64, 32), (11, 2, 40), (3, 19, 63), (0, 0, 144), (21, 27, 200), (16, 48, 300), (9, 5, 600)];

/// f(input, output): per copy: input[s..] -> slot a + s, then slot a + s -> slot b + d, a call,
/// then slot b + d -> output + the copies' running total. A last word is stored through a sum that
/// is also returned: its value must be the address.
fn build() -> Func {
    let mut f = Func::new("slot_address".into(), 0);
    let (input, output) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![input, output];
    f.rets = vec![Cls::I];
    let (sa, sb) = (f.slot(N as u32, 16), f.slot(N as u32, 16));
    let (a, b) = (f.vreg(Cls::I), f.vreg(Cls::I));
    let mut insts = vec![Inst::SlotAddr(a, sa), Inst::SlotAddr(b, sb)];
    let mut at = 0i64;
    let mut kept = Vec::new();
    for &(s, d, n) in &COPIES {
        let (from, mid, to, src, dst) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        insts.push(Inst::IBinI(IOp::Add, U, src, input, s));
        insts.push(Inst::IBinI(IOp::Add, U, from, a, s));
        insts.push(Inst::IBinI(IOp::Add, U, mid, b, d));
        insts.push(Inst::IBinI(IOp::Add, U, to, from, 0));
        insts.push(Inst::Copy(from, src, n));
        insts.push(Inst::Copy(mid, to, n));
        // black_box: a call to the allocator with a `nop`
        insts.push(Inst::Call(Callee::Asm(Box::new(nop())), vec![input], Vec::new()));
        insts.push(Inst::IBinI(IOp::Add, U, dst, output, at));
        insts.push(Inst::Copy(dst, mid, n));
        kept.push(mid);
        at += n as i64;
    }
    // a load through each kept address, after all the calls
    let sum = f.vreg(Cls::I);
    insts.push(Inst::Iconst(sum, 0));
    for m in kept {
        let (x, t) = (f.vreg(Cls::I), f.vreg(Cls::I));
        insts.push(Inst::Load(Mem::Int(1, false), x, m, 0));
        insts.push(Inst::IBin(IOp::Add, U, t, sum, x));
        insts.push(Inst::Mov(sum, t));
    }
    // a sum read as a value: its distance from the slot is the constant
    let (v, dist, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    insts.push(Inst::IBinI(IOp::Add, U, v, a, 72));
    insts.push(Inst::Store(Mem::Int(8, false), v, 0, sum));
    insts.push(Inst::IBin(IOp::Sub, U, dist, v, a));
    insts.push(Inst::Load(Mem::Int(8, false), r, v, 0));
    let out = f.vreg(Cls::I);
    insts.push(Inst::IBin(IOp::Add, U, out, r, dist));
    let b0 = f.block() as usize;
    f.blocks[b0].pos = vec![0; insts.len()];
    f.blocks[b0].insts = insts;
    f.blocks[b0].term = Term::Ret(vec![out]);
    f.verify().unwrap();
    f
}

fn nop() -> AsmBlock {
    let code: &[u8] = if cfg!(target_arch = "aarch64") { &[0x1f, 0x20, 0x03, 0xd5] } else { &[0x90] };
    AsmBlock { code: code.to_vec(), ..AsmBlock::opaque(vec![relax_backend::asm::PReg::int(0)]) }
}

#[test]
fn slot_addresses_copy_the_same_bytes_without_registers() {
    type Entry = extern "C" fn(*const u8, *mut u8) -> u64;
    let input: Vec<u8> = (0..N).map(|i| (i * 37 + 11) as u8).collect();
    let mut want = vec![0u8; 2 * N];
    let (mut at, mut sum) = (0usize, 0u64);
    for &(s, _, n) in &COPIES {
        let (s, n) = (s as usize, n as usize);
        want[at..at + n].copy_from_slice(&input[s..s + n]);
        at += n;
    }
    // (slot b is written again by later copies: each kept byte is read after all of them)
    let mut slot_b = vec![0u8; N];
    for &(s, d, n) in &COPIES {
        let (s, d, n) = (s as usize, d as usize, n as usize);
        slot_b[d..d + n].copy_from_slice(&input[s..s + n]);
    }
    for &(_, d, _) in &COPIES {
        sum += slot_b[d as usize] as u64;
    }
    for off in [false, true] {
        for regs in [false, true] {
            let mut o = options();
            if regs {
                o.opt.push("+checkra".into());
            }
            if off {
                o.opt.push("-slotbase".into());
            }
            let f = build();
            let code = Code::new(&compile(&o, &f)).unwrap();
            // SAFETY: the body reads N bytes of the first pointer and writes the copies' total
            // (below 2 * N) to the second.
            let run: Entry = unsafe { std::mem::transmute(code.ptr()) };
            let mut out = vec![0u8; 2 * N];
            let got = run(input.as_ptr(), out.as_mut_ptr());
            assert_eq!(out, want, "copied bytes, -slotbase {off}");
            assert_eq!(got, sum + 72, "loads through the kept addresses, -slotbase {off}");
        }
    }
    // with it on, no address of the second slot that only copies and loads read has a location
    let o = options();
    #[cfg(target_arch = "x86_64")]
    let cfg = relax_backend::x64::reg_config(&o);
    #[cfg(target_arch = "aarch64")]
    let cfg = relax_backend::arm64::reg_config();
    // (the first slot's address is also read as a value: each other sum of it gets its own)
    let f = regalloc::own_slot_bases(&o, &build()).expect("sums of a slot's address");
    f.verify().unwrap();
    let al = regalloc::allocate(&o, &f, &cfg);
    let slots: Vec<VReg> = f.blocks[0].insts.iter().filter_map(|i| match i { Inst::SlotAddr(d, _) => Some(*d), _ => None }).collect();
    let mut sums = 0;
    for i in &f.blocks[0].insts {
        if let Inst::IBinI(IOp::Add, _, d, base, k) = i {
            if slots.contains(base) && *k != 72 {
                sums += 1;
                assert!(matches!(al.loc[d.0 as usize], regalloc::Loc::None), "{d:?}: {:?}", al.loc[d.0 as usize]);
            }
        }
    }
    assert_eq!(sums, 2 * COPIES.len(), "every sum of a slot's address is based on the frame");
}
