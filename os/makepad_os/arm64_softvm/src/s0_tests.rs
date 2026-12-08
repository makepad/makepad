use crate::{
    audit::AuditEvent,
    cpu::{
        cond_holds,
        decode::{decode_bitmask, decode_insn},
        insn::{DecodedInsn, Op, DECODE_LINE_COST},
        REG_SINK, REG_SP, REG_XZR,
    },
    ram::{decode_code_inval, PageSlot},
    test_asm::*,
    *,
};
use alloc::vec::Vec;
use core::sync::atomic::AtomicBool;
use Width::{W, X};
const RUN: AtomicBool = AtomicBool::new(false);
const HLT: u32 = 0xd440_0000;

fn vm() -> SoftVm {
    SoftVm::new(SoftVmConfig::for_tests(RAM_MIN)).unwrap()
}
fn execute(vm: &mut SoftVm, word: u32) -> StepOutcome {
    vm.ram.try_write_u64(RAM_BASE, u64::from(word) | u64::from(HLT) << 32).unwrap();
    vm.cpu.pc = RAM_BASE;
    vm.cpu.halted = false;
    vm.run(1024, &RUN)
}
fn one(vm: &mut SoftVm, word: u32) {
    assert_eq!(execute(vm, word), StepOutcome::Halted, "word {word:08x}");
}
fn trapped(ec: u8, iss: u32, pc: u64) -> StepOutcome {
    StepOutcome::Trapped { ec, iss, pc }
}

#[test]
fn decoded_insn_is_exactly_16_bytes() {
    assert_eq!(core::mem::size_of::<DecodedInsn>(), 16);
    assert_eq!(core::mem::size_of::<Op>(), 1);
}

#[test]
fn cond_table_matches_spec() {
    for flags in 0u32..16 {
        let n = flags & 8 != 0;
        let z = flags & 4 != 0;
        let c = flags & 2 != 0;
        let v = flags & 1 != 0;
        for cond in 0..16 {
            let yes = [z, c, n, v, c && !z, n == v, !z && n == v, true][usize::from(cond / 2)];
            assert_eq!(cond_holds(flags << 28, cond), yes ^ (cond & 1 != 0 && cond != 15), "{flags} {cond}");
        }
    }
}

#[test]
fn decoder_totality_no_panics() {
    for major in 0..16 {
        for high in 0..8 {
            for op in 0..64 {
                for sub in 0..64 {
                    let word = high << 29 | major << 25 | op << 19 | sub << 10 | 0x203;
                    assert_ne!(decode_insn(word).op, Op::LazyDecode, "{word:08x}");
                }
            }
        }
    }
    let mut random = 0x51b2_9137u32;
    for _ in 0..100_000 {
        random ^= random << 13;
        random ^= random >> 17;
        random ^= random << 5;
        assert_ne!(decode_insn(random).op, Op::LazyDecode);
    }
    use Op::*;
    for (word, op) in [
        (0x91800000, Undef),
        (0x32800000, Undef),
        (0x52c00000, Undef),
        (0xf3400000, Undef),
        (0x53400000, Undef),
        (0x13200000, Undef),
        (0x13008000, Undef),
        (0x93c08000, Extr64),
        (0x33800000, Undef),
        (0x13a00000, Undef),
        (0x13808000, Undef),
        (0x93_800000, Undef),
        (0x0bc00000, Undef),
        (0x0b008000, Undef),
        (0x0a008000, Undef),
        (0x0b600000, Undef),
        (0x0b201400, Undef),
        (0x5ac00800, Rev32),
        (0xdac00800, Rev32In64),
        (0x5ac00c00, Undef),
        (0xdac00c00, Rev64),
        (0x69000000, Undef),
        (0xe9400000, Undef),
        (0x68400000, Undef),
        (0xf8600800, Undef),
        (0xf9800000, Nop),
        (0xf8800000, Nop),
        (0xf8a06800, Nop),
        (0xd8000000, Nop),
        (0xd503201f, Nop),
        (0xd503203f, Nop),
        (0xd503205f, Nop),
        (0xd503209f, Nop),
        (0xd50320bf, Nop),
        (0xd503207f, Wfi),
        (0xd5033f9f, Nop),
        (0xd5033fbf, Nop),
        (0xd5033fdf, Nop),
        (0xd5033f5f, AtomicSlow),
        (0x1ac24020, AtomicSlow),
        (0x9ac25c20, AtomicSlow),
        (0x9ac24020, Undef),
        (0x3d800000, FpSlow),
        (0x6d000000, FpSlow),
        (0x9c000000, FpSlow),
        (0x1f420c20, FpSlow),
        (0x1e23c020, FpSlow),
        (0x1e42f020, FpSlow),
        (0x0fa29020, SimdFpSlow),
        (0x7e30d820, SimdFpSlow),
        (0x4ea1d820, SimdFpSlow),
        (0x4edf3bff, SimdIntSlow),
        (0x7ee18c1f, SimdCmeq),
        (0x0e000400, Undef),
        (0x5e000400, Undef),
        (0x1fa00000, Undef),
        (0xd5033f80, Undef),
        (0xc85f0000, Undef),
        (0x08a00000, Undef),
        (0xdc000000, Undef),
    ] {
        assert_eq!(decode_insn(word).op, op, "{word:08x}");
    }
    for (word, op) in [
        (0xd5384101, MrsFast),
        (0xd5184101, MsrFast),
        (0xd53bd044, MrsFast),
        (0xd51b4200, MsrFast),
        (0xd53be040, MrsFast),
        (0xd51be040, SysSlow),
        (0xf8e10062, Ldadd64),
        (0xc8e1fc62, Cas64),
        (0xf8e18062, Swp64),
        (0x4c407020, SimdLd1),
        (0x4c007020, SimdSt1),
        (0x4cdfa061, SimdLd1),
        (0x4f0007e0, SimdMovi),
        (0x6f00e420, SimdMovi),
        (0x6e228c20, SimdCmeq),
        (0x0e209820, SimdCmeq),
    ] {
        let d = decode_insn(word);
        assert_eq!((d.op, d.aux), (op, word), "{word:08x}");
    }
    let v31 = decode_insn(0x4c4073ff);
    assert_eq!((v31.op, v31.rd, v31.rn), (SimdLd1, 31, REG_SP));
    for (word, rd, rn, rm) in [
        (0x910003ff, REG_SP, REG_SP, 0),
        (0xb10003ff, REG_SINK, REG_SP, 0),
        (0x8b3f63ff, REG_SP, REG_SP, 31),
        (0xeb3f63ff, REG_SINK, REG_SP, 31),
        (0x924003ff, REG_SP, REG_XZR, 0),
        (0xf24003ff, REG_SINK, REG_XZR, 0),
        (0xf83f6bff, REG_XZR, REG_SP, REG_XZR),
        (0xf87f6bff, REG_SINK, REG_SP, REG_XZR),
    ] {
        let d = decode_insn(word);
        assert_eq!((d.rd, d.rn, d.rm), (rd, rn, rm), "{word:08x}");
    }
}

#[test]
fn guest_ram_sparse_speculation_mask_cow_reclaim_and_cross_page() {
    let base = RAM_BASE + 17; // GuestRam itself also permits an unaligned base.
    let mut ram = GuestRam::new(base, 96 << 20).unwrap();
    let pages = 96 << 8;
    assert_eq!((ram.valid_pages(), ram.backing_len(), ram.page_mask()), (pages, 32768, 32767));
    assert_eq!(ram.pa_to_pfn(base - 1), None);
    assert_eq!(ram.pa_to_pfn(base + (96 << 20) - 1), Some(pages - 1));
    assert_eq!(ram.pa_to_pfn(u64::MAX), None);
    assert!(!ram.contains_range(u64::MAX, 8));
    let end = base + ram.size_bytes();
    assert!(ram.contains_range(end, 0));
    ram.try_write_u64(base + 4093, 0x7766554433221100).unwrap();
    assert_eq!(&ram.read_page(1)[..5], &[0x33, 0x44, 0x55, 0x66, 0x77]);
    let snapshot = ram.snapshot_pages();
    assert!(matches!(snapshot[0], PageSlot::Shared(_)));
    assert!(matches!(snapshot[2], PageSlot::Zero));
    assert_eq!(snapshot.len(), pages);
    ram.try_write_u128(base + 4088, u128::MAX).unwrap();
    assert_eq!(ram.try_read_u64(base + 4093).unwrap(), u64::MAX);
    let PageSlot::Shared(old) = &snapshot[0] else { panic!("snapshot page") };
    assert_eq!(&old[4093..], &[0, 0x11, 0x22]);
    ram.zero_range(base + 4088, 16).unwrap();
    assert_eq!(ram.reclaim_zero_pages(), 2);
    assert_eq!(ram.reclaim_zero_pages(), 0);
    ram.try_write_u32(end - 4, 0x1234).unwrap();
    assert!(ram.try_write_u64(end - 4, u64::MAX).is_err());
    assert_eq!(ram.try_read_u32(end - 4), Ok(0x1234));
    let mut dst = [99; 8];
    assert!(ram.read_bytes(end - 4, &mut dst).is_err());
    assert_eq!(dst, [99; 8]);
    ram.mark_code_page(0);
    ram.mark_code_page(ram.backing_len());
    assert!(!ram.is_code_page(ram.backing_len()));
    assert!(ram.try_write_page_mut(ram.backing_len(), 0).is_err());
    assert!(ram.try_write_page_range_mut(0, usize::MAX, 1).is_err());
    assert_eq!(ram.read_page(usize::MAX)[0], 0);
    ram.try_write_u64(base + 60, 1).unwrap();
    ram.zero_range(base + 127, 256).unwrap();
    let lines: Vec<_> = ram.drain_pending_code_inval().map(decode_code_inval).collect();
    assert_eq!(lines, [(0, Some(0)), (0, Some(1)), (0, None)]);
    for (base, size) in [(0, 0), (0, 4097), (u64::MAX - 4095, 4096), (0, RAM_MAX + 4096)] {
        assert!(matches!(GuestRam::new(base, size), Err(SoftVmError::InvalidConfig(_))));
    }
}

#[test]
fn code_cache_clock_eviction_and_lazy_line_decode() {
    let mut ram = GuestRam::new(RAM_BASE, 8 * 4096).unwrap();
    let mut cache = CodeCache::new(8, 3).unwrap();
    ram.try_write_u32(RAM_BASE, NOP).unwrap();
    let p0 = cache.get_or_alloc_slot(0, &mut ram);
    let p3 = cache.get_or_alloc_slot(3, &mut ram);
    assert_ne!(p0, p3);
    cache.decode_line(p0, 0, &ram);
    assert!(cache.is_line_decoded(0, 0));
    assert_eq!(cache.slot_insns(p0)[0].op, Op::Nop);
    assert_eq!(cache.slot_insns(p0)[15].op, Op::Undef);
    assert!(!cache.is_line_decoded(0, 1));
    cache.decode_line(p0, 1, &ram);
    cache.invalidate_line(0, Some(0));
    assert!(!cache.is_line_decoded(0, 0) && cache.is_line_decoded(0, 1));
    cache.invalidate_line(0, None);
    assert!(!cache.is_line_decoded(0, 1) && ram.is_code_page(0));
    assert_eq!(cache.lookup_slot(0), Some(p0));
    cache.get_or_alloc_slot(1, &mut ram);
    assert_eq!(cache.get_or_alloc_slot(2, &mut ram), p0);
    assert_eq!(cache.lookup_slot(0), None);
    assert!(!ram.is_code_page(0));
    cache.get_or_alloc_slot(3, &mut ram); // clock is about to examine this referenced slot
    cache.get_or_alloc_slot(4, &mut ram);
    assert_eq!(cache.lookup_slot(3), Some(p3));
    assert_eq!(cache.lookup_slot(1), None);
    for pfn in 0..8 {
        assert_eq!(ram.is_code_page(pfn), cache.lookup_slot(pfn as u32).is_some());
    }
    assert!(CodeCache::new(8, 0).is_err());
}

#[test]
fn bitmask_decoder_edge_cases() {
    assert_eq!(decode_bitmask(0, 0x27, 0, true, true), Some((0x00ff00ff00ff00ff, 0x00ff00ff00ff00ff)));
    assert_eq!(decode_bitmask(0, 0x27, 4, true, false), Some((0xf00ff00f, 0x000f000f)));
    assert_eq!(decode_bitmask(1, 63, 0, false, true), Some((u64::MAX, u64::MAX)));
    for args in [
        (1, 0, 0, true, false),
        (0, 0x3e, 0, false, true),
        (0, 0x3f, 0, false, true),
        (0, 0x1f, 0, true, true),
        (1, 0x3f, 0, true, true),
        (u32::MAX, 0, 0, false, true),
    ] {
        assert_eq!(decode_bitmask(args.0, args.1, args.2, args.3, args.4), None);
    }
    let mut v = vm();
    v.cpu.set_x(1, 0x8c);
    v.cpu.set_x(2, 0xffff_ffff_8123_4567);
    for (r, s, signed, unsigned, inserted) in
        [(4, 7, 0xffff_ffff_ffff_fff8, 8, 0xff08), (60, 3, 0xffff_ffff_ffff_ffc0, 0xc0, 0xffc0)]
    {
        for (op, expected) in [(Bitfield::Sbfm, signed), (Bitfield::Ubfm, unsigned), (Bitfield::Bfm, inserted)] {
            v.cpu.set_x(0, 0xff00);
            one(&mut v, bitfield(X, op, 0, 1, r, s));
            assert_eq!(v.cpu.x(0), expected);
        }
    }
    for (w, expected) in [(X, 0xffff_ffff_8123_4567), (W, 0x8123_4567)] {
        one(&mut v, extr(w, 0, 1, 2, 0));
        assert_eq!(v.cpu.x(0), expected);
    }
    one(&mut v, extr(W, 0, 1, 2, 4));
    assert_eq!(v.cpu.x(0), 0xc8123456);
}

#[test]
fn exec_int_alu_flags_mul_div_shifts() {
    let mut v = vm();
    for (x, y, op, carry_in, result, flags) in [
        (i64::MIN as u64, 1, AddSub::Subs, true, i64::MAX as u64, 3),
        (0, 0, AddSub::Subs, true, 0, 6),
        (0, 1, AddSub::Subs, true, u64::MAX, 8),
        (u64::MAX, 0, AddSub::Adds, true, 0, 6),
        (i64::MAX as u64, 1, AddSub::Adds, false, i64::MIN as u64, 9),
        (0, 0, AddSub::Subs, false, u64::MAX, 8),
    ] {
        v.cpu.set_x(1, x);
        v.cpu.set_x(2, y);
        v.cpu.nzcv = u32::from(carry_in) << 29;
        one(&mut v, carry(X, op, 0, 1, 2));
        assert_eq!((v.cpu.x(0), v.cpu.nzcv), (result, flags << 28));
    }
    for (word, expected, flags) in [
        (add_imm(X, AddSub::Subs, 0, 1, 1, false), i64::MAX as u64, 3),
        (add_imm(W, AddSub::Subs, 0, 1, 1, false), 0xffff_ffff, 8),
        (add_shift(W, AddSub::Adds, 0, 1, 2, Shift::Lsl, 1), 2, 0),
        (logical_shift(X, Logic::Ands, false, 0, 1, 2, Shift::Lsl, 0), 0, 4),
        (logical_shift(X, Logic::Ands, true, 0, 1, 2, Shift::Lsl, 0), 1 << 63, 8),
        (logical_imm(X, Logic::Ands, 0, 1, true, 0, 0), 0, 4),
    ] {
        v.cpu.set_x(1, 1 << 63);
        v.cpu.set_x(2, 1);
        v.cpu.nzcv = 3 << 28;
        one(&mut v, word);
        assert_eq!((v.cpu.x(0), v.cpu.nzcv), (expected, flags << 28));
    }
    for (w, x, y, op, expected) in [
        (X, i64::MIN as u64, u64::MAX, Binary::Sdiv, i64::MIN as u64),
        (W, 1 << 31, u64::MAX, Binary::Sdiv, 1 << 31),
        (W, 123, 0, Binary::Sdiv, 0),
        (X, 123, 0, Binary::Udiv, 0),
        (X, 19, 3, Binary::Udiv, 6),
        (X, 1, 127, Binary::Lslv, 1 << 63),
        (W, 1 << 31, 63, Binary::Lsrv, 1),
        (W, 1 << 31, 63, Binary::Asrv, 0xffffffff),
        (X, 1, 65, Binary::Rorv, 1 << 63),
    ] {
        v.cpu.set_x(1, x);
        v.cpu.set_x(2, y);
        one(&mut v, binary(w, op, 0, 1, 2));
        assert_eq!(v.cpu.x(0), expected);
    }
    v.cpu.set_x(1, u64::MAX);
    v.cpu.set_x(2, 3);
    v.cpu.set_x(3, 10);
    for (op, expected) in [
        (Multiply::Madd, 7),
        (Multiply::Msub, 13),
        (Multiply::Smaddl, 7),
        (Multiply::Smsubl, 13),
        (Multiply::Umaddl, 0x300000007),
        (Multiply::Umsubl, 10u64.wrapping_sub(0x2fffffffd)),
        (Multiply::Smulh, u64::MAX),
        (Multiply::Umulh, 2),
    ] {
        one(&mut v, multiply(X, op, 0, 1, 2, 3));
        assert_eq!(v.cpu.x(0), expected);
    }
    for (w, op, x, expected) in [
        (X, Unary::Rbit, 1, 1 << 63),
        (W, Unary::Rbit, 1, 1 << 31),
        (X, Unary::RevWord, 0x1122334455667788, 0x4433221188776655),
        (W, Unary::RevWord, 0x11223344, 0x44332211),
        (X, Unary::RevX, 1, 1 << 56),
        (X, Unary::Rev16, 0x11223344, 0x22114433),
        (X, Unary::Clz, 1, 63),
        (W, Unary::Clz, 0, 32),
        (W, Unary::Cls, 0, 31),
        (W, Unary::Cls, u64::MAX, 31),
        (X, Unary::Cls, 0, 63),
        (X, Unary::Cls, u64::MAX, 63),
    ] {
        v.cpu.set_x(1, x);
        one(&mut v, unary(w, op, 0, 1));
        assert_eq!(v.cpu.x(0), expected);
    }
    v.cpu.set_x(1, 3);
    v.cpu.set_x(2, 3);
    v.cpu.nzcv = 0;
    one(&mut v, ccmp(X, true, 1, 2, false, 8, 14));
    assert_eq!(v.cpu.nzcv, 6 << 28);
    one(&mut v, ccmp(W, false, 1, 5, true, 9, 0));
    assert_eq!(v.cpu.nzcv, 0);
    one(&mut v, ccmp(X, true, 1, 3, true, 9, 0));
    assert_eq!(v.cpu.nzcv, 9 << 28);
    for (op, expected) in
        [(Select::Csel, 3), (Select::Csinc, 4), (Select::Csinv, 0xffff_fffc), (Select::Csneg, 0xffff_fffd)]
    {
        one(&mut v, csel(W, op, 0, 1, 2, 0));
        assert_eq!(v.cpu.x(0), expected);
    }
    one(&mut v, logical_imm(X, Logic::Orr, 31, 31, true, 0, 7));
    assert_eq!(v.cpu.x(REG_SP), 255);
    one(&mut v, add_imm(X, AddSub::Add, 31, 31, 1, false));
    assert_eq!(v.cpu.x(REG_SP), 256);
    v.cpu.set_x(2, u32::MAX as u64);
    one(&mut v, add_ext(X, AddSub::Sub, 31, 31, 2, Extend::Sxtw, 2));
    assert_eq!(v.cpu.x(REG_SP), 260);
    one(&mut v, add_imm(X, AddSub::Subs, 31, 31, 260, false));
    assert_eq!((v.cpu.nzcv, v.cpu.x(REG_SP), v.cpu.x(REG_XZR)), (6 << 28, 260, 0));
    v.cpu.set_x(REG_XZR, 12);
    v.cpu.set_w(REG_XZR | 64, 33);
    assert_eq!(v.cpu.x(REG_XZR), 0);
    one(&mut v, mov_wide(W, MoveWide::Movn, 0, 0, 0));
    assert_eq!(v.cpu.x(0), 0xffffffff);
    one(&mut v, mov_wide(X, MoveWide::Movk, 0, 0x1234, 3));
    assert_eq!(v.cpu.x(0), 0x12340000ffffffff);
}

#[test]
fn exec_int_branches_loops_and_same_page_fast_path() {
    use Relative::*;
    let mut v = vm();
    let mut a = Asm::new();
    let again = a.label();
    let function = a.label();
    let nested = a.label();
    let wrong = a.label();
    let done = a.label();
    let ret = a.label();
    a.emit(mov_wide(W, MoveWide::Movz, 0, 3, 0));
    a.bind(again).unwrap();
    a.emit(add_imm(W, AddSub::Subs, 0, 0, 1, false));
    a.relative(Cond(1), again);
    a.relative(Compare { width: W, nonzero: true, rt: 0 }, wrong);
    a.relative(Compare { width: X, nonzero: false, rt: 0 }, ret);
    a.relative(B, wrong);
    a.bind(ret).unwrap();
    a.relative(Adr(5), function);
    a.relative(Adrp(6), function);
    a.relative(Bl, function);
    a.relative(Test { nonzero: false, bit: 40, rt: 1 }, wrong);
    a.relative(Test { nonzero: true, bit: 40, rt: 1 }, done);
    a.bind(wrong).unwrap();
    a.emit(exception(Exception::Brk, 42));
    a.bind(done).unwrap();
    a.emit(HLT);
    for _ in 13..1024 {
        a.emit(NOP);
    }
    a.bind(function).unwrap();
    a.emit(add_imm(X, AddSub::Add, 4, 30, 0, false));
    a.relative(Adr(30), nested);
    a.emit(indirect(Indirect::Blr, 30));
    a.emit(indirect(Indirect::Br, 4));
    a.bind(nested).unwrap();
    a.emit(mov_wide(X, MoveWide::Movz, 1, 1 << 8, 2));
    a.emit(indirect(Indirect::Ret, 30));
    v.ram.write_bytes(RAM_BASE, &a.finish(RAM_BASE).unwrap()).unwrap();
    assert_eq!(v.run(10, &AtomicBool::new(true)), StepOutcome::Stopped);
    assert_eq!(v.run(DECODE_LINE_COST - 1, &RUN), StepOutcome::BudgetExhausted { retired: 0 });
    assert_eq!(v.run(5, &RUN), StepOutcome::BudgetExhausted { retired: 5 });
    assert_eq!(v.cpu.pc, RAM_BASE + 4);
    assert_eq!(v.run(1000, &RUN), StepOutcome::Halted);
    assert_eq!(v.cpu.pc, RAM_BASE + 13 * 4);
    assert_eq!((v.cpu.x(5), v.cpu.x(6)), (RAM_BASE + 4096, RAM_BASE + 4096));
    assert_eq!(v.cpu.x(30), RAM_BASE + 4096 + 12);
    assert_eq!(v.cpu.x(1), 1 << 40);
    assert_eq!(v.cpu.retired_insns, 21);
    assert_eq!((v.cpu.virtual_ticks, v.cpu.insn_tick_rem), (2, 5));
    assert_eq!(v.run(0, &AtomicBool::new(true)), StepOutcome::Halted);
    for (word, ec, iss, delta) in
        [(0xd4000241, 0x15, 18, 4), (0xd4000462, 0x16, 35, 4), (0xd4200680, 0x3c, 52, 0), (0, 0, 0, 0)]
    {
        assert_eq!(execute(&mut v, word), trapped(ec, iss, RAM_BASE));
        assert_eq!(v.cpu.pc, RAM_BASE + delta);
    }
    v.ram.try_write_u32(RAM_BASE + 8, HLT).unwrap();
    v.cpu.set_x(1, 1 << 32);
    for (word, next_pc) in [
        (0x1400_0002, 12), // B +8
        (0x3500_0041, 8),  // CBNZ W1, +8
        (0xb500_0041, 12), // CBNZ X1, +8
        (0x3400_0041, 12), // CBZ W1, +8
    ] {
        one(&mut v, word);
        assert_eq!(v.cpu.pc, RAM_BASE + next_pc);
    }
    v.cpu.set_x(1, RAM_BASE + 3);
    assert_eq!(execute(&mut v, indirect(Indirect::Br, 1)), trapped(0x22, 0, RAM_BASE + 3));
    assert_eq!(v.cpu.pc, RAM_BASE + 3);
    v.cpu.set_x(1, 0);
    assert_eq!(execute(&mut v, indirect(Indirect::Blr, 1)), trapped(0x21, 0x10, 0));
    assert_eq!((v.cpu.pc, v.cpu.x(30)), (0, RAM_BASE + 4));
    assert_eq!(execute(&mut v, WFI), StepOutcome::WaitingForInterrupt { wake_in_ns: None });
    assert_eq!(v.cpu.pc, RAM_BASE + 4);
    assert_eq!(v.run(1, &RUN), StepOutcome::WaitingForInterrupt { wake_in_ns: None });
}

#[test]
fn exec_int_loads_stores_promoted_pairs_and_smc() {
    use PairMode::*;
    use Transfer::*;
    let mut v = vm();
    let data = RAM_BASE + 0x10000;
    let x = 0x8077665544332211;
    let y = 0xfedcba9876543210;
    for (size, bytes, store, load, mode) in [
        (PairSize::Double, 8, Op::Stp64, Op::Ldp64, Offset),
        (PairSize::Double, 8, Op::StpPre64, Op::LdpPre64, Pre),
        (PairSize::Double, 8, Op::StpPost64, Op::LdpPost64, Post),
        (PairSize::Word, 4, Op::Stp32, Op::Ldp32, Offset),
        (PairSize::Word, 4, Op::LdpStpSlow, Op::LdpStpSlow, Pre),
        (PairSize::Word, 4, Op::LdpStpSlow, Op::LdpStpSlow, Post),
        (PairSize::Double, 8, Op::LdpStpSlow, Op::LdpStpSlow, NonTemporal),
    ] {
        v.cpu.set_x(1, x);
        v.cpu.set_x(2, y);
        v.cpu.set_x(3, data);
        let st = pair(size, false, mode, 1, 2, 3, -2);
        let ld = pair(size, true, mode, 1, 2, 3, -2);
        assert_eq!((decode_insn(st).op, decode_insn(ld).op), (store, load));
        one(&mut v, st);
        let wb = if matches!(mode, Pre | Post) { data - 2 * bytes } else { data };
        assert_eq!(v.cpu.x(3), wb);
        let addr = if matches!(mode, Post) { data } else { data - 2 * bytes };
        let mask = if bytes == 4 { u32::MAX as u64 } else { u64::MAX };
        assert_eq!(v.ram.try_read_u64(addr).unwrap() & mask, x & mask);
        v.cpu.set_x(3, data);
        v.cpu.set_x(1, 0);
        v.cpu.set_x(2, 0);
        one(&mut v, ld);
        assert_eq!((v.cpu.x(1), v.cpu.x(2), v.cpu.x(3)), (x & mask, y & mask, wb));
    }
    v.ram.try_write_u64(data, x).unwrap();
    v.ram.try_write_u64(data + 8, y).unwrap();
    v.cpu.set_x(1, data);
    one(&mut v, pair(PairSize::Double, true, Offset, 1, 2, 1, 0));
    assert_eq!((v.cpu.x(1), v.cpu.x(2)), (x, y));
    v.ram.try_write_u64(data, 0x800000017fffffff).unwrap();
    v.cpu.set_x(3, data);
    one(&mut v, pair(PairSize::SignedWord, true, Offset, 1, 2, 3, 0));
    assert_eq!((v.cpu.x(1), v.cpu.x(2)), (0x7fffffff, 0xffffffff80000001));
    for (st, ld, st_op, ld_op, val) in
        [(StrX, LdrX, Op::Stur64, Op::Ldur64, x), (StrW, LdrW, Op::Stur32, Op::Ldur32, 0xffff1234)]
    {
        let s = unscaled(st, 1, 3, -3, Index::Offset);
        let l = unscaled(ld, 2, 3, -3, Index::Offset);
        assert_eq!((decode_insn(s).op, decode_insn(l).op), (st_op, ld_op));
        v.cpu.set_x(3, data + 4096);
        v.cpu.set_x(1, val);
        one(&mut v, s);
        one(&mut v, l);
        assert_eq!(v.cpu.x(2), val);
    }
    v.cpu.set_x(3, data);
    v.cpu.set_x(1, y);
    let st = unscaled(StrX, 1, 3, -8, Index::Pre);
    let ld = unscaled(LdrX, 2, 3, 8, Index::Post);
    assert_eq!((decode_insn(st).op, decode_insn(ld).op), (Op::StrPrePost64, Op::LdrPrePost64));
    one(&mut v, st);
    assert_eq!(v.cpu.x(3), data - 8);
    one(&mut v, ld);
    assert_eq!((v.cpu.x(2), v.cpu.x(3)), (y, data));
    for (extension, index, delta) in [
        (Extend::Uxtw, 0xffff_ffff_0000_0002, 2),
        (Extend::Uxtx, 3, 3),
        (Extend::Sxtw, 0xffff_fffe, -2),
        (Extend::Sxtx, u64::MAX, -1),
    ] {
        for (pairs, size) in [((StrW, LdrW), 4), ((StrX, LdrX), 8)] {
            v.cpu.set_x(4, index);
            one(&mut v, reg_offset(pairs.0, 1, 3, 4, extension, true));
            let addr = data.wrapping_add_signed(delta * size);
            let val = if size == 8 { y } else { y as u32 as u64 };
            assert_eq!(v.ram.try_read_u64(addr).unwrap() & if size == 8 { u64::MAX } else { 0xffffffff }, val);
            one(&mut v, reg_offset(pairs.1, 2, 3, 4, extension, true));
            assert_eq!(v.cpu.x(2), val);
        }
    }
    v.cpu.set_x(1, 0xffff_ffff_ffff_ff80);
    v.cpu.set_x(3, data);
    for (st, ld, val) in [
        (Strb, Ldrb, 128),
        (Strb, LdrsbW, 0xffffff80),
        (Strb, LdrsbX, u64::MAX - 127),
        (Strh, Ldrh, 0xff80),
        (Strh, LdrshW, 0xffffff80),
        (Strh, LdrshX, u64::MAX - 127),
        (StrW, Ldrsw, u64::MAX - 127),
    ] {
        one(&mut v, scaled(st, 1, 3, 1));
        one(&mut v, scaled(ld, 2, 3, 1));
        assert_eq!(v.cpu.x(2), val);
        one(&mut v, unscaled(st, 1, 3, -1, Index::Unprivileged));
        one(&mut v, unscaled(ld, 2, 3, -1, Index::Unprivileged));
        assert_eq!(v.cpu.x(2), val);
    }
    let mut a = Asm::new();
    let pool = a.label();
    a.relative(Relative::Ldr(Literal::Double, 1), pool);
    a.relative(Relative::Ldr(Literal::SignedWord, 2), pool);
    a.emit(HLT);
    a.bind(pool).unwrap();
    a.emit(0x80000000);
    a.emit(0x1234);
    v.ram.write_bytes(RAM_BASE, &a.finish(RAM_BASE).unwrap()).unwrap();
    v.cpu.pc = RAM_BASE;
    v.cpu.halted = false;
    assert_eq!(v.run(256, &RUN), StepOutcome::Halted);
    assert_eq!((v.cpu.x(1), v.cpu.x(2)), (0x123480000000, 0xffffffff80000000));
    let end = RAM_BASE + RAM_MIN;
    v.ram.try_write_u64(end - 8, x).unwrap();
    v.cpu.set_x(3, end - 8);
    for (word, iss) in [
        (pair(PairSize::Double, false, Post, 1, 2, 3, 2), 0x50),
        (pair(PairSize::Double, true, Post, 1, 2, 3, 2), 0x10),
        (unscaled(StrX, 1, 3, 4, Index::Pre), 0x50),
    ] {
        let (r1, r2) = (v.cpu.x(1), v.cpu.x(2));
        assert_eq!(execute(&mut v, word), trapped(0x25, iss, RAM_BASE));
        assert_eq!((v.cpu.pc, v.cpu.x(1), v.cpu.x(2), v.cpu.x(3)), (RAM_BASE, r1, r2, end - 8));
        assert_eq!(v.ram.try_read_u64(end - 8), Ok(x));
    }
    for word in [scaled(Prfm, 1, 3, 4095), 0xd5033f9f, 0xd5033fdf] {
        one(&mut v, word);
    }
    v.cpu.set_x(3, bus::PL011_BASE);
    one(&mut v, scaled(StrX, 1, 3, 0));
    one(&mut v, scaled(LdrX, 2, 3, 0));
    assert_eq!(v.cpu.x(2), 0);

    // STR W0 replaces the very next instruction in its already decoded line.
    v.ram.try_write_u32(RAM_BASE, scaled(StrW, 0, 1, 0)).unwrap();
    v.ram.try_write_u32(RAM_BASE + 4, exception(Exception::Brk, 2)).unwrap();
    v.cpu.set_x(1, RAM_BASE + 4);
    v.cpu.set_w(0, HLT);
    v.cpu.pc = RAM_BASE;
    v.cpu.halted = false;
    assert_eq!(v.run(256, &RUN), StepOutcome::Halted);
    assert_eq!(v.cpu.pc, RAM_BASE + 8);

    // Prewarm BOTH lines before the guest patches the two instructions at +60/+64.
    let patch = mov_wide(X, MoveWide::Movz, 8, 99, 0);
    v.ram.try_write_u32(RAM_BASE + 60, NOP).unwrap();
    v.ram.try_write_u32(RAM_BASE + 64, exception(Exception::Brk, 1)).unwrap();
    v.cpu.pc = RAM_BASE + 60;
    v.cpu.halted = false;
    assert_eq!(v.run(300, &RUN), trapped(0x3c, 1, RAM_BASE + 64));
    v.ram.try_write_u32(RAM_BASE + 56, scaled(StrX, 0, 1, 0)).unwrap();
    v.cpu.set_x(0, u64::from(patch) | u64::from(HLT) << 32);
    v.cpu.set_x(1, RAM_BASE + 60);
    v.cpu.pc = RAM_BASE + 56;
    assert_eq!(v.run(300, &RUN), StepOutcome::Halted);
    assert_eq!((v.cpu.x(8), v.cpu.pc), (99, RAM_BASE + 68));
}

#[test]
fn reset_configuration_entropy_and_audit() {
    let v = vm();
    assert_eq!((v.cpu.el, v.cpu.sp_sel, v.cpu.daif, v.cpu.pc), (1, 1, 0x3c0, RAM_BASE));
    assert_eq!(v.cpu.sctlr_el1, makepad_os_core::arm64::SCTLR_EL1_MMU_OFF);
    let mut cpu = v.cpu;
    cpu.ttbr0_el1 = 0x1234 << 48;
    cpu.ttbr1_el1 = 0xabcd << 48;
    for (tcr, expected) in [(0, 0x34), (1 << 22, 0xcd), (1 << 36, 0x1234), ((1 << 36) | (1 << 22), 0xabcd)] {
        cpu.tcr_el1 = tcr;
        cpu.recompute_asid();
        assert_eq!(cpu.cur_asid, expected);
    }
    let defaults = SoftVmConfig::default();
    assert_eq!((defaults.ram_bytes, defaults.code_cache_pages), (2 << 30, 2048));
    for (bytes, slots, ok) in [
        (RAM_MIN, 64, true),
        (RAM_MAX, 4096, true),
        (RAM_MIN - 1, 64, false),
        (RAM_MIN + 1, 64, false),
        (RAM_MAX + 4096, 64, false),
        (RAM_MIN, 63, false),
        (RAM_MIN, 4097, false),
    ] {
        let cfg = SoftVmConfig { ram_bytes: bytes, code_cache_pages: slots, ..defaults.clone() };
        assert_eq!(cfg.validate().is_ok(), ok);
    }
    let mut rng = SeededEntropy::new([0; 32]);
    let mut bytes = [0; 63];
    assert!(rng.fill_bytes(&mut bytes));
    assert_eq!(
        &bytes[..16],
        &[0x76, 0xb8, 0xe0, 0xad, 0xa0, 0xf1, 0x3d, 0x90, 0x40, 0x5d, 0x6a, 0xe5, 0x53, 0x86, 0xbd, 0x28]
    );
    assert_eq!(rng.next_u64(), Some(0x3851_55be_e707_9f86));
    let mut ring = VmAuditRing::default();
    for generation in 0..258 {
        ring.push(AuditEvent::SnapshotReseeded { generation });
    }
    assert_eq!(ring.dropped, 2);
    for generation in 2..258 {
        assert_eq!(ring.pop(), Some(AuditEvent::SnapshotReseeded { generation }));
    }
    assert_eq!(ring.pop(), None);
}
