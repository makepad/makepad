#![forbid(unsafe_code)]

use super::*;
use relax_backend::{arm64, rir, x64};
use std::collections::BTreeMap;

const ARCHES: [Arch; 3] = [Arch::Arm64Darwin, Arch::Arm64SysV, Arch::X64SysV];
const BASE: u64 = 0x1000_0000_0000;

fn function(start: u32) -> Function {
    Function {
        fn_start_off: start, fn_len: 64, fp_offset: 0, kind: FrameKind::StandardFp,
        saved: Vec::new(), staged: Vec::new(), sites: Vec::new(),
    }
}

fn site(action: Action) -> CallSite {
    CallSite { call_off: 8, call_len: 4, action }
}

#[derive(Default)]
struct Stack(BTreeMap<u64, u64>);

impl StackMemory for Stack {
    fn read_u64(&self, address: u64) -> Option<u64> {
        self.0.get(&address).copied()
    }
}

fn fp(i: u32) -> u64 { 0x10000 - 176 * u64::from(i) }
fn addr(i: u32, off: u32) -> u64 { BASE + u64::from(64 * i + off) }

fn registers(arch: Arch, i: u32) -> RegState {
    let v = 0xabcd_0000_0000_0000 + 100 * u64::from(i);
    let arm = arch != Arch::X64SysV;
    RegState {
        pc: Pc::ReturnAddress(addr(i, 12)), fp: fp(i), sp: fp(i) - 160,
        lr: if arm { addr(i, 12) } else { 0 },
        gpr: std::array::from_fn(|r| if arm || r < 5 { v + r as u64 } else { 0 }),
        fpr: std::array::from_fn(|r| if arm { v + 10 + r as u64 } else { 0 }),
    }
}

fn landing(arch: Arch, i: u32) -> RegState {
    RegState { pc: Pc::Instruction(addr(i, 48)), ..registers(arch, i) }
}

// Oldest to youngest. The spill lists deliberately differ from register order.
fn chain(arch: Arch) -> (Vec<Function>, Stack) {
    let mut stack = Stack::default();
    let mut frames = Vec::new();
    for i in 0..5 {
        let mut f = function(i * 64);
        f.fp_offset = 160;
        f.saved = if arch == Arch::X64SysV {
            vec![14, 3, 12, 15, 13]
        } else {
            (19..=28).rev().chain((0x108..=0x10f).rev()).collect()
        };
        if i < 4 {
            f.sites.push(site(if i == 0 { Action::Catch(48) } else { Action::Cleanup(48) }));
        }
        if i > 0 {
            let parent = registers(arch, i - 1);
            stack.0.insert(fp(i), parent.fp);
            stack.0.insert(fp(i) + 8, addr(i - 1, 12));
            for (k, &r) in f.saved.iter().enumerate() {
                let v = match r {
                    3 => parent.gpr[0],
                    12..=15 => parent.gpr[r as usize - 11],
                    19..=28 => parent.gpr[r as usize - 19],
                    _ => parent.fpr[r as usize - 0x108],
                };
                stack.0.insert(fp(i) - 8 * (k as u64 + 1), v);
            }
        }
        frames.push(f);
    }
    (frames, stack)
}

#[test]
fn reverse_drops_restore_every_register_before_each_landing() {
    for arch in ARCHES {
        let (frames, stack) = chain(arch);
        let bytes = encode(arch, frames).unwrap();
        let table = UnwindTable::parse(&bytes).unwrap();
        let info = table.lookup(11).unwrap();
        let masks = if arch == Arch::X64SysV { (31, 0) } else { (1023, 255) };
        assert_eq!((info.saved_gpr_mask, info.saved_fpr_mask), masks);
        let mut drops = Vec::new();
        let result = unwind(&table, BASE, &stack, registers(arch, 4), PanicKind::Rust, |regs| {
            drops.push(regs);
            CleanupResult::Resume
        });
        assert_eq!(drops, [landing(arch, 3), landing(arch, 2), landing(arch, 1)]);
        assert_eq!(result, UnwindOutcome::Caught(landing(arch, 0)));
    }
}

#[test]
fn nested_catches_resume_and_foreign_panics_skip_rust_catches() {
    for arch in ARCHES {
        let (mut frames, stack) = chain(arch);
        frames[2].sites[0].action = Action::Catch(48);
        frames[0].sites[0].action = Action::CatchAll(48);
        let bytes = encode(arch, frames).unwrap();
        let table = UnwindTable::parse(&bytes).unwrap();
        let walk = |regs, kind, expected: &[u32]| {
            let mut drops = Vec::new();
            let result = unwind(&table, BASE, &stack, regs, kind, |s| {
                drops.push(s);
                CleanupResult::Resume
            });
            assert_eq!(drops, expected.iter().map(|&i| landing(arch, i)).collect::<Vec<_>>());
            let UnwindOutcome::Caught(handler) = result else { panic!("{result:?}") };
            handler
        };
        let inner = walk(registers(arch, 4), PanicKind::Rust, &[3]);
        assert_eq!(inner, landing(arch, 2));
        assert_eq!(walk(inner, PanicKind::Rust, &[1]), landing(arch, 0));
        assert_eq!(walk(registers(arch, 4), PanicKind::Foreign, &[3, 1]), landing(arch, 0));
    }
}

#[test]
fn double_panic_and_nounwind_abort_immediately() {
    for arch in ARCHES {
        let (mut frames, stack) = chain(arch);
        let bytes = encode(arch, frames.clone()).unwrap();
        let mut drops = Vec::new();
        let result = unwind(&UnwindTable::parse(&bytes).unwrap(), BASE, &stack, registers(arch, 4), PanicKind::Rust, |s| {
            drops.push(s);
            CleanupResult::Panicked
        });
        assert_eq!(result, UnwindOutcome::AbortDoublePanic);
        assert_eq!(drops, [landing(arch, 3)]);
        frames[2].sites[0].action = Action::Nounwind;
        let bytes = encode(arch, frames).unwrap();
        let table = UnwindTable::parse(&bytes).unwrap();
        assert_eq!(unwind(&table, BASE, &stack, registers(arch, 4), PanicKind::Rust, |_| panic!()), UnwindOutcome::AbortNounwind);
    }
}

#[test]
fn foreign_frame_hands_off_exact_return_address_and_registers() {
    for arch in ARCHES {
        let (mut frames, stack) = chain(arch);
        let mut guest = frames.split_off(2);
        for f in &mut guest { f.fn_start_off -= 128; }
        let host = encode(arch, frames).unwrap();
        let guest = encode(arch, guest).unwrap();
        let mut drops = Vec::new();
        let mut drop = |s| { drops.push(s); CleanupResult::Resume };
        let first = unwind(&UnwindTable::parse(&guest).unwrap(), BASE + 128, &stack, registers(arch, 4), PanicKind::Rust, &mut drop);
        let UnwindOutcome::HostBoundary(regs) = first else { panic!("{first:?}") };
        assert_eq!(regs, registers(arch, 1));
        let next = unwind(&UnwindTable::parse(&host).unwrap(), BASE, &stack, regs, PanicKind::Rust, &mut drop);
        assert_eq!(next, UnwindOutcome::Caught(landing(arch, 0)));
        assert_eq!(drops, [landing(arch, 3), landing(arch, 2), landing(arch, 1)]);
    }
}

#[test]
fn leaf_and_cold_part_have_distinct_frame_rules() {
    for arch in ARCHES {
        let (mut frames, mut stack) = chain(arch);
        frames[3].kind = FrameKind::OutlinedCold { frameless: false };
        frames[4] = Function { kind: FrameKind::FramelessLeaf, ..function(256) };
        let bytes = encode(arch, frames).unwrap();
        let table = UnwindTable::parse(&bytes).unwrap();
        assert_eq!(table.lookup(256).unwrap().kind, FrameKind::FramelessLeaf);
        assert_eq!(table.lookup(203).unwrap().kind, FrameKind::OutlinedCold { frameless: false });
        let mut leaf = RegState { pc: Pc::Instruction(addr(4, 4)), ..registers(arch, 3) };
        if arch == Arch::X64SysV {
            leaf.sp -= 8;
            stack.0.insert(leaf.sp, addr(3, 12));
        }
        let mut drops = Vec::new();
        let result = unwind(&table, BASE, &stack, leaf, PanicKind::Rust, |s| {
            drops.push(s);
            CleanupResult::Resume
        });
        assert_eq!(drops, [landing(arch, 3), landing(arch, 2), landing(arch, 1)]);
        assert_eq!(result, UnwindOutcome::Caught(landing(arch, 0)));
        leaf.lr = addr(4, 8);
        stack.0.insert(leaf.sp, addr(4, 8));
        assert_eq!(unwind(&table, BASE, &stack, leaf, PanicKind::Rust, |_| panic!()), UnwindOutcome::AbortCorruptFrame);
    }
}

#[test]
fn corrupt_stack_fails_during_search_before_drops() {
    for arch in ARCHES {
        let (frames, mut stack) = chain(arch);
        let bytes = encode(arch, frames).unwrap();
        let table = UnwindTable::parse(&bytes).unwrap();
        let check = |stack: &Stack, regs| {
            assert_eq!(unwind(&table, BASE, stack, regs, PanicKind::Rust, |_| panic!()), UnwindOutcome::AbortCorruptFrame);
        };
        let initial = registers(arch, 4);
        check(&stack, RegState { fp: u64::MAX - 15, sp: u64::MAX - 175, ..initial });
        check(&stack, RegState { fp: u64::MAX - 15, sp: u64::MAX - 175, ..registers(arch, 0) });
        check(&stack, RegState { sp: initial.sp + 1, ..initial });
        if arch != Arch::X64SysV {
            check(&stack, RegState { pc: Pc::ReturnAddress(addr(0, 11)), ..registers(arch, 0) });
        }
        for bad in [fp(2), fp(3), fp(1) + 1, 0, u64::MAX] {
            stack.0.insert(fp(2), bad);
            check(&stack, initial);
        }
        stack.0.insert(fp(2), fp(1));
        stack.0.remove(&(fp(2) - 8));
        check(&stack, initial);
    }
}

#[test]
fn staged_arguments_are_removed_before_landing() {
    let arch = Arch::X64SysV;
    let (mut frames, stack) = chain(arch);
    frames[3].staged = vec![(32, 16), (12, 48)];
    let bytes = encode(arch, frames).unwrap();
    let table = UnwindTable::parse(&bytes).unwrap();
    let mut start = registers(arch, 3);
    start.sp -= 48;
    assert_eq!(table.lookup(203).unwrap().staged_bytes, 48);
    assert_eq!(table.lookup(204).unwrap().staged_bytes, 0);
    let mut drops = Vec::new();
    let result = unwind(&table, BASE, &stack, start, PanicKind::Rust, |s| {
        drops.push(s);
        CleanupResult::Resume
    });
    assert_eq!(drops[0], landing(arch, 3));
    assert_eq!(result, UnwindOutcome::Caught(landing(arch, 0)));
}

fn emit(arch: Arch, invoke: bool, force_frame: bool) -> rir::Compiled {
    let mut f = rir::Func::new("unwind".into(), 0);
    let arg = f.vreg(rir::Cls::I);
    f.params.push(arg.into());
    f.push_ret(rir::Cls::I);
    f.block();
    if invoke {
        let out = f.vreg(rir::Cls::I);
        let (normal, pad) = (f.block(), f.block());
        let call = f.ops.call(rir::Callee::Part(None), [arg], [out]);
        f.blocks.at_mut(0).push(call, 1);
        f.blocks[0].term = rir::Term::Invoke(normal, pad);
        f.blocks[normal as usize].term = rir::Term::Ret1(out);
        f.blocks[pad as usize].term = rir::Term::Ret1(arg);
    } else {
        f.blocks[0].term = rir::Term::Ret1(arg);
    }
    emit_with(arch, &f, force_frame)
}

fn emit_with(arch: Arch, f: &rir::Func, force_frame: bool) -> rir::Compiled {
    let mut options = relax_session::Options::default();
    if force_frame { options.opt.push("-frameless".into()); }
    if arch == Arch::X64SysV {
        x64::compile(&options, f, &x64::Env::standalone(false)).unwrap()
    } else {
        arm64::compile(&options, f, &arm64::Env::standalone(false)).unwrap()
    }
}

#[test]
fn actual_emitter_zero_size_prologues_and_joined_trailers() {
    for arch in ARCHES {
        for framed in [false, true] {
            let part = emit(arch, false, framed);
            let one = Function::from_compiled(arch, 128, &part).unwrap();
            assert_eq!(one[0].kind, if framed { FrameKind::StandardFp } else { FrameKind::FramelessLeaf });
            assert_eq!(one[0].fp_offset, 0);
            let host = emit(arch, true, false);
            let mut body = if arch == Arch::X64SysV {
                x64::join_part(host, part).unwrap()
            } else {
                arm64::join_part(host, part).unwrap()
            };
            let split = rir::split_unwind_info(&body.code);
            let info = split.host.unwrap();
            let (part_off, _) = split.part.unwrap();
            let functions = Function::from_compiled(arch, 128, &body).unwrap();
            assert_eq!(functions[0].saved, info.saved.as_ref());
            assert_eq!(functions[0].fp_offset, info.sp_off);
            let bytes = encode(arch, functions).unwrap();
            let table = UnwindTable::parse(&bytes).unwrap();
            let (ret, stub) = info.pads[0];
            assert_eq!(table.lookup(128 + ret - 1).unwrap().site.unwrap().action, Action::Cleanup(stub));
            assert_eq!(table.lookup(128 + ret).unwrap().site, None);
            let cold = table.lookup(128 + part_off).unwrap();
            assert_eq!(cold.fn_start_off, 128 + part_off);
            assert_eq!(cold.kind, FrameKind::OutlinedCold { frameless: !framed });
            assert!(table.lookup(128 + body.text_len).is_none());
            body.code.pop();
            assert!(Function::from_compiled(arch, 128, &body).is_err());
        }
    }
}

#[test]
fn compiled_trailer_preserves_unsorted_saves_and_staging_without_a_pad() {
    let arch = Arch::X64SysV;
    let mut body = emit(arch, false, true);
    body.code.truncate(4);
    body.code.resize(64, 0);
    body.text_len = 64;
    body.frame_size = 8;
    for word in rir::unwind_info_words(&[15, 3, 12], &[(32, 48)], &[(16, 32), (32, 16)], 32) {
        body.code.extend(word.to_le_bytes());
    }
    let bytes = encode(arch, Function::from_compiled(arch, 32, &body).unwrap()).unwrap();
    let table = UnwindTable::parse(&bytes).unwrap();
    let first = table.lookup(47).unwrap();
    assert_eq!((first.staged_bytes, first.site), (32, None));
    let second = table.lookup(63).unwrap();
    assert_eq!(second.saved, [4, 0, 1]);
    assert_eq!(second.saved_gpr_mask, 19);
    assert_eq!(second.staged_bytes, 16);
    assert_eq!(second.site.unwrap().action, Action::Cleanup(48));
}

#[test]
fn a_planned_frame_that_no_path_makes_is_no_frame() {
    // a sibling call alone: its staging is laid out, and no path makes a frame for it
    for arch in ARCHES {
        let conv = if arch == Arch::X64SysV { rir::CConv::SysV64 } else { rir::CConv::Aapcs64 };
        let mut f = rir::Func::new("sibling".into(), 0);
        let arg = f.vreg(rir::Cls::I);
        f.params.push(arg.into());
        f.block();
        let sig = f.ops.new_csig(rir::CSig { conv, args: vec![rir::CArg::Scalar(rir::Mem::Int(8, false))], ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: true, math: false });
        let call = f.ops.call(rir::Callee::CFn(7, sig), [arg], []);
        f.blocks.at_mut(0).push(call, 1);
        f.blocks[0].term = rir::Term::Ret0;
        let framed = emit_with(arch, &f, true);
        assert_eq!(Function::from_compiled(arch, 128, &framed).unwrap()[0].kind, FrameKind::StandardFp);
        assert!(framed.frame_size > 0, "the call's staging is planned");
        let body = emit_with(arch, &f, false);
        let info = rir::split_unwind_info(&body.code).host.unwrap();
        assert_eq!((body.frame_size, info.sp_off, info.saved.len()), (0, 0, 0), "{arch:?}");
        let functions = Function::from_compiled(arch, 128, &body).unwrap();
        assert_eq!((functions[0].kind, functions[0].fp_offset, functions[0].saved.len()), (FrameKind::FramelessLeaf, 0, 0));
        encode(arch, functions).unwrap();
    }
    // a trailer with a frame that the code never makes is malformed
    for (arch, code, saved) in [(Arch::X64SysV, [0xe9, 0, 0, 0, 0, 0xcc, 0xcc, 0xcc], 3), (Arch::Arm64SysV, [0, 0, 0, 0x14, 0, 0, 0, 0x14], 19)] {
        let body = |saved: &[u32], pads: &[(u32, u32)], sp_off: u32| {
            let mut body = emit(arch, false, false);
            body.code = code.to_vec();
            body.text_len = 8;
            body.frame_size = if arch == Arch::X64SysV { sp_off - 8 * saved.len() as u32 } else { sp_off };
            for word in rir::unwind_info_words(saved, pads, &[], sp_off) { body.code.extend(word.to_le_bytes()); }
            Function::from_compiled(arch, 128, &body).map(|f| f[0].kind)
        };
        assert_eq!(body(&[], &[], 0), Ok(FrameKind::FramelessLeaf));
        assert_eq!(body(&[saved], &[], 16), Err(UnwindError::Trailer), "a saved register");
        assert_eq!(body(&[], &[], 16), Err(UnwindError::Trailer), "a frame size");
        assert_eq!(body(&[], &[(4, 4)], 0), Err(UnwindError::Trailer), "a call without a frame");
    }
    // `bl .+8`, `bl .-4`, `blr x0` and `blr x30`, first or last; not `br x16`, `ret` or `b`.
    for (op, call) in [(0x9400_0002u32, true), (0x97ff_ffff, true), (0xd63f_0000, true), (0xd63f_03c0, true), (0xd61f_0200, false), (0xd65f_03c0, false), (0x17ff_ffff, false)] {
        for code in [[op, 0xd503_201f], [0xd503_201f, op]] {
            let mut body = emit(Arch::Arm64SysV, false, false);
            body.code = code.iter().flat_map(|w| w.to_le_bytes()).collect();
            body.text_len = 8;
            body.frame_size = 0;
            for word in rir::unwind_info_words(&[], &[], &[], 0) { body.code.extend(word.to_le_bytes()); }
            let functions = Function::from_compiled(Arch::Arm64SysV, 128, &body);
            if call { assert_eq!(functions.unwrap_err(), UnwindError::Trailer, "{op:#x}"); } else { assert_eq!(functions.unwrap()[0].kind, FrameKind::FramelessLeaf, "{op:#x}"); }
        }
    }
}

#[test]
fn deterministic_paged_indexes_and_wide_shape_ids() {
    let mut frames = Vec::new();
    for mask in 0..300u32 {
        let mut f = function(mask * 1024);
        f.fn_len = 960;
        f.fp_offset = 80;
        f.saved = (0..10).filter(|i| mask & (1 << i) != 0).map(|i| 19 + i).collect();
        for n in 0..39 {
            let action = match n % 4 {
                0 => Action::Catch(820),
                1 => Action::Cleanup(412),
                2 => Action::CatchAll(0),
                _ => Action::Nounwind,
            };
            f.sites.push(CallSite { call_off: 8 * n + 4, call_len: 4, action });
        }
        frames.push(f);
    }
    let arch = Arch::Arm64SysV;
    let bytes = encode(arch, frames.clone()).unwrap();
    let table = UnwindTable::parse(&bytes).unwrap();
    for (i, f) in frames.iter().enumerate() {
        let start = f.fn_start_off;
        assert_eq!(table.lookup(start).unwrap().saved_gpr_mask, i as u16);
        assert!(table.lookup(start + f.fn_len).is_none());
        for &s in &f.sites {
            assert_eq!(table.lookup(start + s.call_off + 3).unwrap().site, Some(s));
            assert_eq!(table.lookup(start + s.call_off + 4).unwrap().site, None);
        }
    }
    frames.reverse();
    for f in &mut frames { f.sites.reverse(); }
    assert_eq!(encode(arch, frames).unwrap(), bytes);
}

#[test]
fn tables_do_not_depend_on_the_workers() {
    for arch in ARCHES {
        let x64 = arch == Arch::X64SysV;
        for count in [0, 1, 15, 16, 17, 33, 257, 1000] {
            let frames: Vec<_> = (0..count).map(|i| {
                let mut f = function(i * 80 + i / 7 * 16);
                let saved = i % if x64 { 6 } else { 11 };
                f.saved = (0..saved).map(|k| if !x64 { 19 + k } else if k == 0 { 3 } else { 11 + k }).collect();
                f.fp_offset = 96 + i % 5 * 16;
                if i % 3 == 0 { f.sites = (0..i % 40).map(|k| CallSite { call_off: k, call_len: 1, action: Action::Cleanup(60 - k / 4 * 4) }).collect(); }
                if x64 && i % 4 == 0 { f.staged = vec![(12, 16), (40, 32)]; }
                f
            }).collect();
            let serial = encode(arch, frames.clone()).unwrap();
            let placed: Vec<_> = frames.iter().map(|f| (f.fn_start_off, f)).collect();
            for workers in [0, 1, 2, 3, 7, 16, 64] {
                assert_eq!(encode_placed(arch, &placed, workers).unwrap(), serial, "{arch:?} {count} functions, {workers} workers");
            }
            // A split check refuses what the whole one does, whichever run meets it.
            let table = UnwindTable::shaped(&serial).unwrap();
            let blocks = frames.len().div_ceil(16);
            for cut in 1..blocks { table.check(0..cut).unwrap(); table.check(cut..blocks).unwrap(); }
        }
        let mut frames: Vec<_> = (0..100).map(|i| function(i * 64)).collect();
        let error = |frames: &[Function], workers| encode_placed(arch, &frames.iter().map(|f| (f.fn_start_off, f)).collect::<Vec<_>>(), workers).unwrap_err();
        frames[70].fn_start_off -= 4;
        assert_eq!(error(&frames, 1), UnwindError::Range);
        frames[40].fp_offset = 8;
        for workers in [1, 2, 7, 64] { assert_eq!(error(&frames, workers), UnwindError::Shape); }
    }
}

#[test]
fn invalid_ranges_pads_shapes_and_staging_fail_closed() {
    let arch = Arch::X64SysV;
    let unaligned = Function { sites: vec![site(Action::Cleanup(5))], ..function(0) };
    assert!(encode(Arch::Arm64Darwin, vec![unaligned]).is_err());
    assert!(encode(Arch::Arm64SysV, vec![function(2)]).is_err());
    assert!(encode(arch, vec![function(16), function(64)]).is_err());
    assert!(encode(arch, vec![function(u32::MAX - 60)]).is_err());
    for bad in [
        Function { fn_len: 0, ..function(0) },
        Function { saved: vec![3], ..function(0) },
        Function { saved: vec![3, 3], fp_offset: 16, ..function(0) },
        Function { saved: vec![0x108], fp_offset: 16, ..function(0) },
        Function { kind: FrameKind::FramelessLeaf, fp_offset: 16, ..function(0) },
        Function { staged: vec![(16, 16), (16, 32)], ..function(0) },
        Function { staged: vec![(65, 16)], ..function(0) },
        Function { staged: vec![(16, 8)], ..function(0) },
        Function { sites: vec![site(Action::Cleanup(64))], ..function(0) },
        Function { sites: vec![site(Action::CatchAll(u32::MAX))], ..function(0) },
        Function { sites: vec![site(Action::Nounwind); 2], ..function(0) },
        Function { sites: vec![CallSite { call_off: 63, ..site(Action::Catch(4)) }], ..function(0) },
        Function { sites: vec![CallSite { call_len: 0, ..site(Action::Catch(4)) }], ..function(0) },
    ] {
        assert!(encode(arch, vec![bad]).is_err());
    }
    let empty = encode(arch, vec![]).unwrap();
    assert!(UnwindTable::parse(&empty).unwrap().lookup(0).is_none());
    let mut wide = function(0);
    wide.fn_len = u32::MAX;
    wide.sites = vec![CallSite { call_off: 0, call_len: u32::MAX, action: Action::Cleanup(u32::MAX - 1) }];
    let bytes = encode(arch, vec![wide]).unwrap();
    let table = UnwindTable::parse(&bytes).unwrap();
    assert!(table.lookup(u32::MAX - 1).unwrap().site.is_some());
    assert!(table.lookup(u32::MAX).is_none());
}

#[test]
fn zero_lsda_and_identical_masks_with_distinct_slot_orders() {
    let arch = Arch::X64SysV;
    let mut a = Function { saved: vec![12, 3], fp_offset: 16, ..function(0) };
    let mut b = a.clone();
    b.fn_start_off = 64;
    let same = encode(arch, vec![a.clone(), b.clone()]).unwrap();
    // Header, one shape end and three shape bytes, two four-byte rows.
    assert_eq!(same.len(), 18 + 4 + 3 + 2 * 4);
    b.saved.reverse();
    a.sites.push(CallSite { call_off: 59, call_len: 5, action: Action::Cleanup(0) });
    let bytes = encode(arch, vec![a, b]).unwrap();
    let table = UnwindTable::parse(&bytes).unwrap();
    let left = table.lookup(63).unwrap();
    let right = table.lookup(64).unwrap();
    assert_eq!(left.saved_gpr_mask, right.saved_gpr_mask);
    assert_eq!(left.saved, [1, 0]);
    assert_eq!(right.saved, [0, 1]);
    assert_eq!(left.site.unwrap().action, Action::Cleanup(0));
    assert_eq!(right.site, None);
}

#[test]
fn hostile_wire_inputs_and_truncations() {
    let arch = Arch::X64SysV;
    let mut frames: Vec<_> = (0..18).map(|i| function(80 * i)).collect();
    frames[0].staged.push((12, 16));
    frames[0].sites = (0..18).map(|i| CallSite {
        call_off: 2 * i, call_len: 1, action: Action::Cleanup(60 - i),
    }).collect();
    let bytes = encode(arch, frames).unwrap();
    assert_eq!(&bytes[..10], b"MKPUNW01\x01\x02");
    for cut in 0..bytes.len() {
        assert!(UnwindTable::parse(&bytes[..cut]).is_err(), "cut {cut}");
    }
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(UnwindTable::parse(&longer).is_err());
    for i in 0..bytes.len() {
        for b in [0, 1, 0x7f, 0x80, 0xfe, 0xff] {
            let mut input = bytes.clone();
            input[i] = b;
            if let Ok(table) = UnwindTable::parse(&input) {
                for pc in [0, 11, 33, 80, 80 * 16, u32::MAX] { let _ = table.lookup(pc); }
            }
        }
    }
    // One shape and no restart. Exercise each independent length and ID.
    let simple = encode(arch, vec![Function { sites: vec![site(Action::Cleanup(40))], ..function(0) }]).unwrap();
    for i in [0, 8, 9, 10, 14, 18, 22, 25, 27, 28, 29, 30, 31] {
        let mut input = simple.clone();
        input[i] = 255;
        assert!(UnwindTable::parse(&input).is_err(), "byte {i}");
    }
    for i in [23, 27] {
        let mut input = bytes.clone();
        input[i] ^= 1;
        assert!(UnwindTable::parse(&input).is_err(), "restart byte {i}");
    }
}

#[test]
fn makepad_scale_ledger() {
    // Measured in the host's relax_compiler symbols using function starts and
    // nonzero LSDA pads (7,457 functions, 63,336 ranges). Bins: 0, 1, 2, 3-4,
    // 5-8, ..., 129+. Keep the zero-pad fraction and one range per nonempty
    // function, rescale excess sites proportionally to reach 120,000. Columns
    // are scaled functions, scaled sites, and measured median text bytes.
    let bins = [
        (18707, 0, 200), (5565, 5565, 280), (4050, 4963, 392), (4318, 6705, 592),
        (5961, 13061, 800), (5445, 18614, 1248), (3091, 18400, 2464),
        (1830, 19560, 5100), (684, 13858, 9432), (349, 19274, 23152),
    ];
    let mut frames = Vec::new();
    for (count, total, len) in bins {
        for i in 0..count {
            let n = total / count + u32::from(i < total % count);
            let mut f = function(0);
            f.fn_len = len;
            if n == 0 && i % 2 == 0 {
                f.kind = FrameKind::FramelessLeaf;
            } else {
                if i % 31 == 0 { f.kind = FrameKind::OutlinedCold { frameless: false }; }
                let gprs = (n + i % 5).min(10);
                f.saved.extend(19..19 + gprs);
                if i % 17 == 0 { f.saved.extend(0x108..0x10a); }
                f.fp_offset = 16 * (6 + i % 12 + n);
            }
            for j in 0..n {
                let call_off = (j + 1) * (len / (n + 1) / 4 * 3) & !3;
                let pad = len - 4 - 16 * (j - j / 5);
                let action = if (i + j) % 6 == 0 { Action::CatchAll(pad) } else { Action::Cleanup(pad) };
                f.sites.push(CallSite { call_off, call_len: 4, action });
            }
            frames.push(f);
        }
    }
    assert_eq!(frames.len(), 50_000);
    assert_eq!(frames.iter().map(|f| f.sites.len()).sum::<usize>(), 120_000);
    // Mix functions of different sizes. Sample both plain frames and pad hits.
    let mut start = 0;
    let mut probes = Vec::new();
    let mut hits = 0;
    for i in 0..frames.len() {
        let f = &mut frames[i * 7919 % 50_000];
        f.fn_start_off = start;
        let off = if f.sites.is_empty() { 0 } else {
            hits += 1;
            f.sites[i % f.sites.len()].call_off + 3
        };
        probes.push(start + off);
        start = (start + f.fn_len + 15) & !15;
    }
    let bytes = encode(Arch::Arm64Darwin, frames.clone()).unwrap();
    for f in &mut frames { f.sites.clear(); }
    let plain = encode(Arch::Arm64Darwin, frames).unwrap().len();
    let table = UnwindTable::parse(&bytes).unwrap();
    let size = bytes.len();
    let lsda = size - plain;
    let mut found = 0;
    let clock = std::time::Instant::now();
    for i in 0..100_000 {
        let pc = probes[i * 3571 % probes.len()];
        let frame = std::hint::black_box(table.lookup(pc)).unwrap();
        found += usize::from(frame.site.is_some());
    }
    let nanos = clock.elapsed().as_nanos() as f64 / 100_000.0;
    assert_eq!(found, hits * 2);
    println!("50,000 functions / 120,000 sites: {size} B ({:.3} B/function all-in), {plain} B without sites, {lsda} B LSDA ({:.3} B/site), {nanos:.1} ns/lookup",
        size as f64 / 50_000.0, lsda as f64 / 120_000.0);
    for (profile, baseline) in [("LLVM host", 8_882_336), ("LLVM -Oz LTO", 4_357_248)] {
        println!("synthetic table vs {profile}: {size} / {baseline} B = {:.2}%, difference {} B",
            size as f64 * 100.0 / baseline as f64, baseline - size);
    }
    assert!(size < 4_357_248);
}

#[test]
fn a_walk_searches_past_cleanups_and_stops_at_each_one_it_executes() {
    for arch in ARCHES {
        let (mut frames, stack) = chain(arch);
        frames[2].sites = vec![site(Action::Catch(48))];
        let bytes = encode(arch, frames).unwrap();
        let table = UnwindTable::linked(&bytes).unwrap();
        let go = |i, phase| walk(&table, BASE, &stack, registers(arch, i), PanicKind::Rust, phase);
        let caught = Stop::Done(UnwindOutcome::Caught(landing(arch, 2)));
        assert_eq!(go(4, Phase::Search { cleaning: None }), caught);
        assert_eq!(go(4, Phase::Execute), Stop::Cleanup { landing: landing(arch, 3), caller: Some(registers(arch, 2)) });
        assert_eq!(go(2, Phase::Execute), caught);
        // a panic of a destructor may be caught before it reaches the frame being cleaned up
        assert_eq!(go(4, Phase::Search { cleaning: Some(fp(1)) }), caught);
        assert_eq!(go(4, Phase::Search { cleaning: Some(fp(3)) }), Stop::Done(UnwindOutcome::AbortDoublePanic));
    }
}

#[test]
fn the_trampolines_describe_their_catch_frame() {
    for arch in [Arch::X64SysV, Arch::Arm64SysV] {
        let (object, frames) = trampoline::object(arch).unwrap();
        for name in ["__mkp_begin_unwind", trampoline::RESUME, "__mkp_land", "__mkp_try"] {
            assert!(object.defs.iter().any(|d| d.global && d.name == name && object.sections[d.section as usize].exec), "{name}");
        }
        let [(name, frame)] = &frames[..] else { panic!("{frames:?}") };
        assert_eq!(*name, "__mkp_try");
        let bytes = encode(arch, vec![frame.clone()]).unwrap();
        let call = frame.sites[0];
        let found = UnwindTable::parse(&bytes).unwrap().lookup(call.call_off + call.call_len - 1).unwrap();
        assert_eq!(found.site, Some(call));
    }
    assert!(trampoline::object(Arch::Arm64Darwin).is_err());
}
