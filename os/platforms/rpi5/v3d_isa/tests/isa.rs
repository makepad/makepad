#![forbid(unsafe_code)]

use makepad_os_v3d_isa::{
    decode, encode, fmt_insn,
    golden::{CS, VS, COLOR_FS, TEXTURE_FS},
    isa::*,
};
use Src::{Imm, Rf};

const NA: Src = Src::None;
const DISCARD: Dst = Dst::NONE;

fn check(insn: Instruction, word: u64) {
    assert_eq!(encode(insn), Ok(word), "{insn:?}");
    let decoded = decode(word).unwrap_or_else(|e| panic!("{word:#018x}: {e}"));
    assert_eq!(encode(decoded), Ok(word), "{decoded:?}");
    assert!(!fmt_insn(word).starts_with(".word"));
}

fn check_shader(program: &[Alu], words: &[u64]) {
    assert_eq!(program.len(), words.len());
    for (&alu, &word) in program.iter().zip(words) {
        check(Instruction::Alu(alu), word);
        assert_eq!(decode(word), Ok(Instruction::Alu(alu)));
    }
}

fn vertex_code(coordinate: bool) -> Vec<Alu> {
    let n = Alu::default();
    let mut code = vec![];
    let inputs: &[u8] = if coordinate { &[4,5] } else { &[4,5,13,14,15,16] };
    for (row, &r) in inputs.iter().enumerate() {
        code.push(n.add(Add::LdvpmvIn, Dst::Rf(r), Imm(row as u8), NA));
    }
    let uniform = |r| n.signal(Sig::Ldunifrf, Some(Dst::Rf(r)));
    code.extend([
        uniform(6),
        uniform(7),
        uniform(9).mul(Mul::Fmul, Dst::Rf(8), Rf(4), Rf(6)),
        n.add(Add::Ftoin, Dst::Rf(10), Rf(8), NA).mul(Mul::Fmul, Dst::Rf(11), Rf(5), Rf(7)),
    ]);
    let y = n.add(Add::Ftoin, Dst::Rf(11), Rf(11), NA);
    code.push(if coordinate { y.mul(Mul::Mov, Dst::Rf(12), Imm(0), NA) } else { y });
    code.push(n.add(Add::Vpack, Dst::Rf(10), Rf(10), Rf(11))
        .mul(Mul::Mov, Dst::Rf(11), Imm(40), NA));
    let outputs = if coordinate { [4,5,12,11,10,9,11] } else { [10,9,11,13,14,15,16] };
    for r in outputs {
        code.push(n.mul(Mul::Mov, Dst::Magic(Magic::Vpm), Rf(r), NA));
    }
    code.extend([n.add(Add::Vpmwt, DISCARD, NA, NA), n.signal(Sig::Thrsw, None), n, n, n]);
    code
}

fn fragment_code(textured: bool) -> Vec<Alu> {
    let n = Alu::default();
    let switch = n.signal(Sig::Thrsw, None);
    let load = |r| n.signal(Sig::Ldvary, Some(Dst::Rf(r)));
    let add_c = |alu: Alu, r| alu.add(Add::Fadd, Dst::Rf(r), Rf(0), Rf(r));
    let perspective = |alu: Alu, r| alu.mul(Mul::Fmul, Dst::Rf(r), Rf(r), Rf(4));
    let rg = n.add(Add::Vfpack, Dst::Rf(10), Rf(5), Rf(6));
    let mut code = vec![
        load(5).add(Add::Mov, Dst::Rf(4), Rf(3), NA),
        add_c(load(6), 5),
    ];
    if textured {
        code.extend([
            perspective(add_c(n, 6), 5),
            perspective(n.signal(Sig::Wrtmuc, None), 6),
            n.mul(Mul::Mov, Dst::Magic(Magic::Tmut), Rf(6), NA),
            n.mul(Mul::Mov, Dst::Magic(Magic::Tmus), Rf(5), NA),
            switch, n, n,
        ]);
        for r in 5..=8 {
            code.push(n.signal(Sig::Ldtmu, Some(Dst::Rf(r))));
        }
        code.push(rg);
    } else {
        code.extend([
            perspective(add_c(load(7), 6), 5),
            perspective(add_c(load(8), 7), 6),
            perspective(add_c(n, 8), 7),
            perspective(rg, 8),
        ]);
    }
    code.extend([
        n.add(Add::Vfpack, Dst::Rf(11), Rf(7), Rf(8)).mul(Mul::Vftounorm8, Dst::Rf(10), Rf(10), NA),
        n.mul(Mul::Vftounorm8, Dst::Rf(11), Rf(11), NA),
        n.add(Add::Vpack, Dst::Rf(10), Rf(10), Rf(11)),
        n.mul(Mul::Mov, Dst::Magic(Magic::Tlbu), Rf(10), NA),
        switch, n, n, n,
    ]);
    code
}

#[test]
fn golden_89_literals_and_all_expanded_delay_slots() {
    // §5 has two standalone nops, 20 + 22 + 12 + 19 table rows and 14
    // corner vectors. The four programs expand to 80 executable words.
    let n = Alu::default();
    check(Instruction::Alu(n), 0x3800_3186_bb03_f000);
    check(Instruction::Alu(n.signal(Sig::Thrsw, None)), 0x3820_3186_bb03_f000);
    check_shader(&vertex_code(true), &CS);
    check_shader(&vertex_code(false), &VS);
    check_shader(&fragment_code(false), &COLOR_FS);
    check_shader(&fragment_code(true), &TEXTURE_FS);

    let mut sat = n.add(Add::Fmov, Dst::Rf(5), Rf(5), NA);
    sat.add.unpack_a = Unpack::Sat;
    let mut ff = n.mul(Mul::Vfmul, Dst::Rf(4), Rf(5), Rf(6));
    ff.mul.unpack_a = Unpack::Ff;
    let r4 = Dst::Rf(4);
    for (alu, word) in [
        (n.add(Add::Fadd, r4, Rf(5), Rf(2)), 0x3800_2184_0503_f085),
        (n.add(Add::Faddnf, r4, Rf(2), Rf(5)), 0x3800_2184_0503_f142),
        (n.add(Add::Fmin, r4, Rf(5), Rf(2)), 0x3800_2184_8503_f085),
        (n.add(Add::Fmax, r4, Rf(2), Rf(5)), 0x3800_2184_8503_f142),
        (sat, 0x3800_2185_f903_f150),
        (n.add(Add::Fcmp, DISCARD, Rf(5), Imm(0)).flags(Cond::PUSHN), 0x39e0_b186_c503_f140),
        (Alu::clrmsf(Cond::IFA), 0x39c8_3186_ba03_f006),
        (n.add(Add::Recip, r4, Rf(5), NA), 0x3800_2184_bc03_f160),
        (ff, 0x1400_1106_bb14_6000),
        (n.mul(Mul::V8dot, r4, Rf(5), Rf(6)), 0x2c00_1106_bb14_6000),
        (n.add(Add::Stvpmv, DISCARD, Imm(0), Rf(4)), 0x39c0_2180_be03_f004),
    ] {
        check(Instruction::Alu(alu), word);
    }
    let rel = Branch::relative(0x100, BranchCond::Always);
    let any = Branch { msfign: Msfign::P, ..Branch::relative(0x20, BranchCond::Anyna) };
    let reg = Branch { offset: 0, bdi: BranchTarget::Regfile, raddr_a: 12, ..rel };
    check(Instruction::Branch(any), 0x0200_0025_0020_1000);
    check(Instruction::Branch(rel), 0x0200_0100_0000_1000);
    check(Instruction::Branch(reg), 0x0200_0000_0000_3300);
}

#[test]
fn conditions_and_signal_address_sharing() {
    for bits in 0..=255 {
        let c = Cond(bits);
        let valid = bits < 128 && bits != 0x10;
        let alu = Alu::default().flags(c);
        let word = encode(Instruction::Alu(alu));
        assert_eq!(word.is_ok(), valid);
        if valid {
            let (a, m) = c.actions().unwrap();
            assert_eq!(Cond::new(a, m), Ok(c));
            assert_eq!(word.unwrap() >> 46 & 127, bits as u64);
            assert_eq!(decode(word.unwrap()), Ok(Instruction::Alu(alu)));
        }
    }
    assert!(Cond::new(Action::Set(Flag::Pushz), Action::Set(Flag::Pushn)).is_err());
    assert!(Cond::new(Action::If(Predicate::Ifb), Action::Set(Flag::Nornc)).is_err());
    for code in 0..32 {
        let sig = Sig::try_from(code).unwrap();
        let addr = matches!(code, 4..=13 | 16 | 17 | 20 | 21 | 25..=27);
        let dst = addr.then_some(Dst::Magic(Magic::Quad));
        let alu = Alu::default().signal(sig, dst);
        assert_eq!(sig.writes_address(), addr);
        assert_eq!(sig.writes_rf0(), matches!(code, 2 | 3 | 6..=11 | 20 | 21 | 24));
        let result = encode(Instruction::Alu(alu));
        if matches!(code, 14 | 15 | 23 | 28..=31) {
            assert!(result.is_err());
            continue;
        }
        let word = result.unwrap();
        assert_eq!(word >> 53 & 31, code as u64);
        assert_eq!(word >> 46 & 127, if addr { 69 } else { 0 });
        assert_eq!(decode(word), Ok(Instruction::Alu(alu)));
        if addr {
            assert!(encode(Instruction::Alu(alu.flags(Cond::IFA))).is_err());
            assert!(encode(Instruction::Alu(alu.signal(sig, None))).is_err());
        } else {
            assert!(encode(Instruction::Alu(alu.signal(sig, Some(Dst::Rf(3))))).is_err());
        }
    }
}

#[test]
fn magic_destinations_and_vpm_direction() {
    for id in 0..64 {
        let m = Magic::try_from(id).unwrap();
        let alu = Alu::default().mul(Mul::Mov, Dst::Magic(m), Rf(63), NA);
        let encoded = encode(Instruction::Alu(alu));
        assert_eq!(encoded.is_ok(), matches!(id, 5..=18 | 32..=46 | 55));
        if let Ok(word) = encoded {
            assert_eq!(word >> 38 & 63, id as u64);
            assert_eq!(decode(word), Ok(Instruction::Alu(alu)));
        }
        for op in [Add::LdvpmvOut, Add::LdvpmdOut, Add::LdvpmgOut] {
            let b = if op == Add::LdvpmgOut { Rf(1) } else { NA };
            let insn = Instruction::Alu(Alu::default().add(op, Dst::Rf(id), Rf(63), b));
            let word = encode(insn).unwrap();
            assert_eq!(word >> 44 & 1, 1);
            assert_eq!(decode(word), Ok(insn));
        }
    }
}

#[test]
fn immediates_follow_swapped_operands_and_unpack() {
    let d = Dst::Rf(8);
    let n = Alu::default();
    for i in 0..64 {
        let bits = small_imm(i);
        assert_eq!(bits.is_some(), i < 48);
        if let Some(value) = bits {
            assert_eq!(small_imm_index(value), Some(i));
            match i {
                0..=15 => assert_eq!(value, i as u32),
                16..=31 => assert_eq!(value as i32, i as i32 - 32),
                _ => assert_eq!(value, 2f32.powi(i as i32 - 40).to_bits()),
            }
        }
        for (alu, code) in [
            (n.add(Add::Fadd, d, Imm(i), Rf(3)), 15),
            (n.add(Add::Fmax, d, Rf(3), Imm(i)), 14),
            (n.mul(Mul::Fmul, d, Imm(i), Rf(3)), 30),
            (n.mul(Mul::Sub, d, Rf(3), Imm(i)), 31),
        ] {
            let encoded = encode(Instruction::Alu(alu));
            assert_eq!(encoded.is_ok(), i < 48);
            if let Ok(word) = encoded {
                assert_eq!(word >> 53 & 31, code);
                check(Instruction::Alu(alu), word);
            }
        }
    }
    assert_eq!(small_imm_index(1.25f32.to_bits()), None);
    let mut alu = n.add(Add::Fmin, d, Imm(2), Rf(3));
    alu.add.unpack_a = Unpack::Abs;
    alu.add.unpack_b = Unpack::High;
    alu.add.pack = Pack::Low;
    let word = encode(Instruction::Alu(alu)).unwrap();
    assert_eq!(word >> 53 & 31, 15);
    assert_eq!(word >> 24 & 255, 128 + 16 + 12);
    assert_eq!(fmt_insn(word), "fmin rf8.l, rf3.h, 2.abs ; nop");
    for invalid in [
        n.add(Add::Fmax, d, Rf(1), Rf(1)),
        n.add(Add::Add, d, Imm(1), Imm(2)),
        n.add(Add::Mov, d, Rf(64), NA),
        n.add(Add::Add, Dst::Rf(64), Rf(1), Rf(2)),
        n.add(Add::Fsub, d, Rf(1), NA),
        n.mul(Mul::Mov, d, Imm(1), NA).signal(Sig::Thrsw, None),
    ] {
        assert!(encode(Instruction::Alu(invalid)).is_err());
    }
}

#[test]
fn negative_relative_branch_and_reserved_fields() {
    let b = Branch {
        bdu: Some(BranchTarget::Regfile),
        raddr_a: 63,
        msfign: Msfign::Q,
        ..Branch::relative(-40, BranchCond::Allna)
    };
    let word = encode(Instruction::Branch(b)).unwrap();
    assert_eq!(word, 0x02ff_ffdf_ff41_dfc0);
    assert_eq!(decode(word), Ok(Instruction::Branch(b)));
    assert_eq!(fmt_insn(word), "b.allna.q rel -0x28, ub rf63");
    for invalid in [
        0, 0x0100_0000_0000_0000, word | 1, word | 1 << 18, word | 1 << 23,
        word | 1 << 17, word | 1 << 21, word & !(1 << 14), word & !(6 << 32),
    ] {
        assert!(decode(invalid).is_err(), "{invalid:#018x}");
        assert!(fmt_insn(invalid).starts_with(".word"));
    }
    assert!(encode(Instruction::Branch(Branch::relative(3, BranchCond::A0))).is_err());
}

#[test]
fn opcode_and_subopcode_space() {
    // Vary the raw second read field across all opcodes. Only fixed arity,
    // VPM stores and waits need non-default destinations in these probes.
    for op in 0u64..=255 {
        for b in 0..64 {
            let valid = match op {
                0..=116 | 120..=185 | 189 | 190 | 192..=212 | 240..=244
                    | 247 | 248 | 250..=254 => true,
                186 => b < 8,
                187 => matches!(b, 0..=18 | 32..=34 | 36..=38 | 48..=51),
                188 => matches!(b, 0..=2 | 32..=41),
                191 => matches!(b, 0 | 5 | 10 | 15),
                245 => b & 12 != 0,
                246 => b & 3 != 3 && (b < 32 && b & 12 != 0 || (32..40).contains(&b)),
                249 => b < 20 || b < 27 && b & 3 != 3,
                _ => false,
            };
            let base = match op {
                187 if matches!(b, 0 | 15 | 16 | 48..=51) => 0x3800_3186_0003_f000,
                190 => 0x3800_2180_0003_f000,
                _ => 0x3800_2184_0003_f000,
            };
            let word = base | op << 24 | b;
            let decoded = decode(word);
            assert_eq!(decoded.is_ok(), valid, "Add {op}/{b}: {decoded:?}");
            if let Ok(insn) = decoded {
                assert_eq!(encode(insn), Ok(word));
            }
        }
    }
    for op in 1u64..=63 {
        for d in 0..64 {
            let valid = match op {
                1..=11 | 16..=63 => true,
                14 => d < 20 || d < 27 && d & 3 != 3 || matches!(d, 32..=39 | 48 | 49 | 63),
                _ => false,
            };
            let base = if op == 14 && d == 63 { 0x0000_3186_bb00_0000 } else { 0x0000_1106_bb00_0000 };
            let word = base | op << 58 | d << 12;
            let decoded = decode(word);
            assert_eq!(decoded.is_ok(), valid, "Mul {op}/{d}: {decoded:?}");
            if let Ok(insn) = decoded {
                assert_eq!(encode(insn), Ok(word));
            }
        }
    }
}

#[test]
fn combined_signals_and_dot_modes() {
    let dst = Dst::Rf(12);
    let load = Alu::default().signal(Sig::ThrswLdtmuWrtmuc, Some(dst));
    let word = encode(Instruction::Alu(load)).unwrap();
    assert_eq!(fmt_insn(word), "nop ; nop ; thrsw ; ldtmu rf12 ; wrtmuc");
    for (ops, selector) in [
        (Alu::sdot(dst, Rf(1), Rf(2)), 51),
        (Alu::udot(dst, Rf(1), Rf(2)), 48),
    ] {
        check(Instruction::Alu(ops[0]), 0x3800_3186_bb03_f000 | selector);
        check(Instruction::Alu(ops[1]), 0x2c00_1306_bb04_2000);
    }
}
