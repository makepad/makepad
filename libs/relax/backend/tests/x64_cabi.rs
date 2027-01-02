//! Check both explicit conventions against rustc-built callees and callers on every x86-64 OS.
#![cfg(target_arch = "x86_64")]
use relax_backend::{exec::Code, rir::*, x64};

#[repr(C)]
#[derive(Clone, Copy)]
struct Mixed { integer: i64, float: f64 }

fn mix(a: i64, b: f64, p: Mixed, c: i64, d: i64, e: f64, f: i64, g: i64, h: i64) -> Mixed {
    Mixed { integer: a + 3 * p.integer + 5 * c + 7 * d + 11 * f + 13 * g + 17 * h, float: b + 2.0 * p.float + 4.0 * e }
}

extern "sysv64" fn sysv(a: i64, b: f64, p: Mixed, c: i64, d: i64, e: f64, f: i64, g: i64, h: i64) -> Mixed {
    mix(a, b, p, c, d, e, f, g, h)
}

extern "win64" fn win(a: i64, b: f64, p: Mixed, c: i64, d: i64, e: f64, f: i64, g: i64, h: i64) -> Mixed {
    mix(a, b, p, c, d, e, f, g, h)
}

fn signature(conv: CConv) -> CSig {
    let i = CArg::Scalar(Mem::Int(8, true));
    let f = CArg::Scalar(Mem::F64);
    let pair = CAgg { size: 16, align: 8, fields: vec![(0, Mem::Int(8, true)), (8, Mem::F64)] };
    CSig { conv, args: vec![i.clone(), f.clone(), CArg::Agg(pair.clone()), i.clone(), i.clone(), f, i.clone(), i.clone(), i],
        ret: Some(pair), n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false }
}

fn forwarding_body(body: CConv, callee: CConv, regs: bool) -> Code {
    let mut f = Func::new("explicit_x64_abi".into(), 0);
    f.aux_mut().cabi = Some(Box::new(signature(body)));
    // Aggregate result address, then scalar values or addresses of aggregate arguments.
    for cls in [Cls::I, Cls::I, Cls::F64, Cls::I, Cls::I, Cls::I, Cls::F64, Cls::I, Cls::I, Cls::I] {
        let v = f.vreg(cls);
        f.params.push(v.into());
    }
    let target = f.vreg(Cls::I);
    let addr = match callee { CConv::SysV64 => sysv as *const () as usize, CConv::Win64 => win as *const () as usize, _ => unreachable!() };
    let b = f.block();
    let sig = f.ops.new_csig(signature(callee));
    let args: Vec<_> = f.param_vregs().collect();
    f.blocks.at_mut(b as usize).replace(&vec![
        Inst::Iconst(target, addr as i64),
        f.ops.call(Callee::CIndirect(target, sig), args, []),
    ], &vec![0, 0]);
    f.blocks[b as usize].term = Term::Ret0;
    f.verify().unwrap();
    let env = x64::Env::standalone(regs);
    let c = x64::compile(&relax_session::Options::default(), &f, &env).unwrap();
    assert!(c.relocs.is_empty());
    Code::new(&c.code).unwrap()
}

#[test]
fn explicit_conventions_cross_native_boundaries() {
    for body in [CConv::SysV64, CConv::Win64] {
        for callee in [CConv::SysV64, CConv::Win64] {
            for regs in [false, true] {
                let code = forwarding_body(body, callee, regs);
                let p = Mixed { integer: 3, float: 4.0 };
                let result = unsafe {
                    match body {
                        CConv::SysV64 => {
                            let run: extern "sysv64" fn(i64, f64, Mixed, i64, i64, f64, i64, i64, i64) -> Mixed = std::mem::transmute(code.ptr());
                            run(2, 1.5, p, 5, 7, 2.25, 11, 13, 17)
                        }
                        CConv::Win64 => {
                            let run: extern "win64" fn(i64, f64, Mixed, i64, i64, f64, i64, i64, i64) -> Mixed = std::mem::transmute(code.ptr());
                            run(2, 1.5, p, 5, 7, 2.25, 11, 13, 17)
                        }
                        _ => unreachable!(),
                    }
                };
                assert_eq!(result.integer, 664, "{body:?} -> {callee:?}, regs={regs}");
                assert_eq!(result.float, 18.5, "{body:?} -> {callee:?}, regs={regs}");
            }
        }
    }
}

extern "sysv64" fn nine(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64, g: u64, h: u64, i: u64) -> u64 {
    [a, b, c, d, e, f, g, h, i].iter().enumerate().map(|(k, x)| x.wrapping_mul(k as u64 + 1)).fold(0, u64::wrapping_add)
}
extern "sysv64" fn seven(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64, g: u64) -> u64 {
    nine(a, b, c, d, e, f, g, 0, 0) ^ 0x55
}

/// Each kind of stack argument (a register, two sizes of constant, an earlier result) arrives, and
/// the unwind information records each call's staging area.
#[test]
fn every_kind_of_stack_argument_arrives() {
    for keep in [false, true] {
        let mut f = Func::new("stack_args".into(), 0);
        let [x, y, f9, f7, small, big, r, s, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x, y, f9, f7]);
        f.push_ret(Cls::I);
        let b = f.block() as usize;
        let calls = [
            f.ops.call(Callee::Indirect(f9), [x, y, x, y, x, y, small, big, x], [r]),
            f.ops.call(Callee::Indirect(f7), [r, y, x, y, x, y, r], [s]),
        ];
        let mut insts = vec![Inst::Iconst(small, -7), Inst::Iconst(big, 1 << 40), calls[0]];
        let ret = if keep {
            insts.extend([calls[1], Inst::IBin(IOp::Xor, IntTy { bits: 64, signed: false }, out, r, s)]);
            out
        } else {
            r
        };
        f.blocks.at_mut(b).set_insts(insts, 0);
        f.blocks[b].term = Term::Ret1(ret);
        f.verify().unwrap();
        let c = x64::compile(&relax_session::Options::default(), &f, &x64::Env::standalone(true)).unwrap();
        assert!(relax_backend::rir::split_unwind_info(&c.code).host.is_none_or(|i| i.staged.len() == 1 + keep as usize));
        let code = Code::new(&c.code).unwrap();
        type Entry = extern "sysv64" fn(u64, u64, extern "sysv64" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64, extern "sysv64" fn(u64, u64, u64, u64, u64, u64, u64) -> u64) -> u64;
        let run: Entry = unsafe { std::mem::transmute(code.ptr()) };
        let (x, y) = (3, 1 << 50);
        let r = nine(x, y, x, y, x, y, -7i64 as u64, 1 << 40, x);
        assert_eq!(run(x, y, nine, seven), if keep { r ^ seven(r, y, x, y, x, y, r) } else { r });
    }
}

/// Two copies of one value live across a call share a register and a slot: one store in front of
/// the call, one load after it.
#[test]
fn copies_are_saved_once_around_a_call() {
    extern "sysv64" fn clobber(x: f64) -> f64 { x + 1.0 }
    let mut f = Func::new("saved_once".into(), 0);
    let g = f.vreg(Cls::I);
    let [x, y, r, s, out] = std::array::from_fn(|_| f.vreg(Cls::F64));
    f.set_params([g, x]);
    f.push_ret(Cls::F64);
    let b = f.block() as usize;
    let call = f.ops.call(Callee::Indirect(g), [x], [r]);
    f.blocks.at_mut(b).set_insts(vec![
        Inst::Mov(y, x), call, Inst::FBin(FOp::Sub, true, s, r, y), Inst::FBin(FOp::Mul, true, out, s, x),
    ], 0);
    f.blocks[b].term = Term::Ret1(out);
    f.verify().unwrap();
    let c = x64::compile(&relax_session::Options::default(), &f, &x64::Env::standalone(true)).unwrap();
    let text = relax_backend::asm::dis_x64::decode(&c.code[..c.text_len as usize], 0);
    let moves: Vec<_> = text.iter().filter(|i| i.mnem.starts_with("mov") && i.ops.contains("xmm") && i.ops.contains('[')).map(|i| i.ops.to_string()).collect();
    assert_eq!(moves.len(), 2, "one save and one restore: {moves:?}");
    assert!(text.iter().any(|i| i.mnem == "leave"), "a frame and no register to restore: leave");
    let code = Code::new(&c.code).unwrap();
    let run: extern "sysv64" fn(extern "sysv64" fn(f64) -> f64, f64) -> f64 = unsafe { std::mem::transmute(code.ptr()) };
    assert_eq!(run(clobber, 2.5), 2.5);
}

/// Both register banks overflow. The last two arguments arrive on the stack
/// in integer/float order and leave in float/integer order.
#[test]
fn mixed_stack_arguments_keep_source_order() {
    extern "sysv64" fn take(
        _: u64, _: u64, _: u64, _: u64, _: u64, _: u64,
        _: f64, _: f64, _: f64, _: f64, _: f64, _: f64, _: f64, _: f64,
        y: f64, x: u64,
    ) -> u64 { x ^ y.to_bits().rotate_left(17) }

    let mut f = Func::new("mixed_stack".into(), 0);
    let ints: [VReg; 6] = std::array::from_fn(|_| f.vreg(Cls::I));
    let floats: [VReg; 8] = std::array::from_fn(|_| f.vreg(Cls::F64));
    let (x, y, r) = (f.vreg(Cls::I), f.vreg(Cls::F64), f.vreg(Cls::I));
    let mut args = [ints.as_slice(), floats.as_slice(), &[x, y]].concat();
    f.set_params(&args);
    f.push_ret(Cls::I);
    args.swap(14, 15);
    let b = f.block() as usize;
    let call = f.ops.call(Callee::Indirect(ints[0]), args, [r]);
    f.blocks.at_mut(b).push(call, 0);
    f.blocks[b].term = Term::Ret1(r);
    f.verify().unwrap();
    let c = x64::compile(&relax_session::Options::default(), &f, &x64::Env::standalone(true)).unwrap();
    let code = Code::new(&c.code).unwrap();
    type Entry = extern "sysv64" fn(usize, u64, u64, u64, u64, u64, f64, f64, f64, f64, f64, f64, f64, f64, u64, f64) -> u64;
    let run: Entry = unsafe { std::mem::transmute(code.ptr()) };
    let (x, y) = (0x1234_5678_90ab_cdef, -3.25f64);
    assert_eq!(run(take as *const () as usize, 1, 2, 3, 4, 5, 1., 2., 3., 4., 5., 6., 7., 8., x, y), x ^ y.to_bits().rotate_left(17));
}
