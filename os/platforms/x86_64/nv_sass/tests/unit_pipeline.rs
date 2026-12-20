//! The CPU gate (Gate 3): the encoder against words the sm_120 driver itself wrote, the CUBIN
//! and QMD/constant-bank ABI, and each pipeline stage's own invariants with its verifier shown
//! to reject a broken input. Runs on any host.

mod common;

use common::*;
use makepad_os_nv_sass::cubin::{eiattr, parse_nv_info, ElfView};
use makepad_os_nv_sass::isa::disasm::decode;
use makepad_os_nv_sass::isa::*;
use makepad_os_nv_sass::mir::{successors, Block, FlatFunc, MInst, MNode, MirFunc, VRef};
use makepad_os_nv_sass::{cf_reconv, lower_ir, regalloc, sched, Cbuf0Writer, CompileOptions, CompiledSass, SchedMode};
use makepad_script::LiveId;

const MODES: [SchedMode; 2] = [SchedMode::Conservative, SchedMode::DependencyGraph];
const CTRL_FREE: u64 = (1 << 41) - 1;

/// Instruction words the sm_120 driver wrote for the probe's PTX micro-kernels (`lo`, `hi`
/// without the control field, the driver's disassembly).
const DRIVER_WORDS: &[(u64, u64, &str)] = &[
    (0x5f80000004048823, 0x00000000ff, "@!P0 FFMA R4, R4, 1.84467440737095516160e+19, RZ"),
    (0x0000000707078220, 0x0000400000, "@!P0 FMUL R7, R7, R7"),
    (0x0000000202028835, 0x00078e0000, "@!P0 IADD R2, R2, 0x2"),
    (0x0000000102038835, 0x00078e0000, "@!P0 IADD R3, R2, 0x1"),
    (0x7fffffff00048802, 0x0000000f00, "@!P0 MOV R4, 0x7fffffff"),
    (0x0000000000048202, 0x0000000f00, "@!P0 MOV R4, R0"),
    (0xc1c0000009099421, 0x0000000000, "@!P1 FADD R9, R9, -24"),
    (0x5f80000005059823, 0x00000000ff, "@!P1 FFMA R5, R5, 1.84467440737095516160e+19, RZ"),
    (0x4b80000000009820, 0x0000400000, "@!P1 FMUL R0, R0, 16777216"),
    (0x000000000000094d, 0x0003800000, "@P0 EXIT"),
    (0x0000000300040824, 0x00078e02ff, "@P0 IMAD R4, R0, 0x3, RZ"),
    (0x0000000405050212, 0x00078e3cff, "@P0 LOP3.LUT R5, R5, R4, RZ, 0x3c, !PT"),
    (0x0000000300040308, 0x0000001400, "@P0 MUFU.RSQ R4, R3"),
    (0x0000000405051212, 0x00078e3cff, "@P1 LOP3.LUT R5, R5, R4, RZ, 0x3c, !PT"),
    (0x0000000000007b1d, 0x0000010000, "BAR.SYNC.DEFER_BLOCKING 0x0"),
    (0x0000000000007941, 0x0003800200, "BSYNC.RECONVERGENT B0"),
    (0x0000000000017941, 0x0003800200, "BSYNC.RECONVERGENT B1"),
    (0x000000000000794d, 0x0003800000, "EXIT"),
    (0x0000000000177305, 0x0000207100, "F2I.FLOOR.NTZ R23, R0"),
    (0x0000000000157305, 0x0000203100, "F2I.NTZ R21, R0"),
    (0x00000000000b7305, 0x000020f100, "F2I.TRUNC.NTZ R11, R0"),
    (0x0000000000197305, 0x000020b000, "F2I.U32.CEIL.NTZ R25, R0"),
    (0x0000000000097305, 0x000020f000, "F2I.U32.TRUNC.NTZ R9, R0"),
    (0x80000005000b7221, 0x0000000000, "FADD R11, R0, -R5"),
    (0x00000005000f7209, 0x0003800000, "FMNMX R15, R0, R5, PT"),
    (0x0000000500117209, 0x0007800000, "FMNMX R17, R0, R5, !PT"),
    (0x3e22f98300047820, 0x000040c000, "FMUL.RZ R4, R0, 0.15915493667125701904"),
    (0x0000000000137307, 0x0000201000, "FRND R19, R0"),
    (0x00000000000f7307, 0x0000209000, "FRND.CEIL R15, R0"),
    (0x00000000000d7307, 0x0000205000, "FRND.FLOOR R13, R0"),
    (0x0000000000117307, 0x000020d000, "FRND.TRUNC R17, R0"),
    (0x00000007040b7208, 0x0006000000, "FSEL R11, R4, R7, !P4"),
    (0x00000007040d7208, 0x0006800000, "FSEL R13, R4, R7, !P5"),
    (0x000000050000720b, 0x0003f26000, "FSETP.GE.AND P1, PT, R0, R5, PT"),
    (0xc2fc00000000780b, 0x0003f0e000, "FSETP.GEU.AND P0, PT, R0, -126, PT"),
    (0x008000000000780b, 0x0003f2e200, "FSETP.GEU.AND P1, PT, |R0|, 1.175494350822287508e-38, PT"),
    (0x000000050000720b, 0x0003f04000, "FSETP.GT.AND P0, PT, R0, R5, PT"),
    (0x000000050000720b, 0x0003fac000, "FSETP.GTU.AND P5, PT, R0, R5, PT"),
    (0x000000050000720b, 0x0003fc8000, "FSETP.NAN.AND P6, PT, R0, R5, PT"),
    (0x000000050000720b, 0x0003f45000, "FSETP.NE.AND P2, PT, R0, R5, PT"),
    (0x000000050000720b, 0x0003f6d000, "FSETP.NEU.AND P3, PT, R0, R5, PT"),
    (0x0000000000077245, 0x0000201400, "I2FP.F32.S32 R7, R0"),
    (0x0000000000057245, 0x0000201000, "I2FP.F32.U32 R5, R0"),
    (0x00000006020a7235, 0x00078e0200, "IADD.64 R10, R2, R6"),
    (0xff80000005007824, 0x00078e0204, "IMAD R0, R5, -0x800000, R4"),
    (0x00000005000d7227, 0x00078e00ff, "IMAD.HI.U32 R13, R0, R5, RZ"),
    (0x0000000005057227, 0x00078e00ff, "IMAD.HI.U32 R5, R5, R0, RZ"),
    (0x0000000800097824, 0x00078e00ff, "IMAD.SHL.U32 R9, R0, 0x8, RZ"),
    (0x0000001000067825, 0x00078e0206, "IMAD.WIDE R6, R0, 0x10, R6"),
    (0x000000040d027825, 0x00078e0002, "IMAD.WIDE.U32 R2, R13, 0x4, R2"),
    (0x0000000405027825, 0x00078e0002, "IMAD.WIDE.U32 R2, R5, 0x4, R2"),
    (0xffffffe80700780c, 0x0003f06270, "ISETP.GE.AND P0, PT, R7, -0x18, PT"),
    (0x000000010700780c, 0x0003f06270, "ISETP.GE.AND P0, PT, R7, 0x1, PT"),
    (0x000000640000780c, 0x0003f06070, "ISETP.GE.U32.AND P0, PT, R0, 0x64, PT"),
    (0x000000fe0000780c, 0x0003f06070, "ISETP.GE.U32.AND P0, PT, R0, 0xfe, PT"),
    (0x000000fe0700780c, 0x0003f04270, "ISETP.GT.AND P0, PT, R7, 0xfe, PT"),
    (0x000000000900720c, 0x0003f04270, "ISETP.GT.AND P0, PT, R9, R0, PT"),
    (0x727fffff0000780c, 0x0003f04070, "ISETP.GT.U32.AND P0, PT, R0, 0x727fffff, PT"),
    (0x000000fd0000780c, 0x0003f04070, "ISETP.GT.U32.AND P0, PT, R0, 0xfd, PT"),
    (0x000000fd0700780c, 0x0000704470, "ISETP.GT.U32.OR P0, PT, R7, 0xfd, P0"),
    (0x000000010300780c, 0x0000703470, "ISETP.LE.U32.OR P0, PT, R3, 0x1, P0"),
    (0x000000030300780c, 0x0000703470, "ISETP.LE.U32.OR P0, PT, R3, 0x3, P0"),
    (0x000000050000720c, 0x0004701870, "ISETP.LT.U32.XOR P0, PT, R0, R5, !P0"),
    (0x000000ff0600720c, 0x0000f25270, "ISETP.NE.AND P1, PT, R6, RZ, P1"),
    (0x000000ff0700720c, 0x0003f25270, "ISETP.NE.AND P1, PT, R7, RZ, PT"),
    (0x000000000900720c, 0x0003f05070, "ISETP.NE.U32.AND P0, PT, R9, R0, PT"),
    (0x000000ff0700720c, 0x0003f25070, "ISETP.NE.U32.AND P1, PT, R7, RZ, PT"),
    (0x0000df00ff017b82, 0x0000000800, "LDC R1, c[0x0][0x37c]"),
    (0x0000e200ff0b7b82, 0x0000000800, "LDC R11, c[0x0][0x388]"),
    (0x0000e000ff027b82, 0x0000000a00, "LDC.64 R2, c[0x0][0x380]"),
    (0x0000e000ff047b82, 0x0000000a00, "LDC.64 R4, c[0x0][0x380]"),
    (0x00006b00ff0477ac, 0x0008000a00, "LDCU.64 UR4, c[0x0][0x358]"),
    (0x0000000402007981, 0x000c1e1900, "LDG.E R0, desc[UR4][R2.64]"),
    (0x0000040404007981, 0x000c1e1900, "LDG.E R0, desc[UR4][R4.64+0x4]"),
    (0x0000000008087984, 0x0000000800, "LDS R8, [R8]"),
    (0x0000000400117308, 0x0000000000, "MUFU.COS R17, R4"),
    (0x0000000000057308, 0x0000000800, "MUFU.EX2 R5, R0"),
    (0x0000000500077308, 0x0000000800, "MUFU.EX2 R7, R5"),
    (0x0000000000077308, 0x0000000c00, "MUFU.LG2 R7, R0"),
    (0x0000000000097308, 0x0000000c00, "MUFU.LG2 R9, R0"),
    (0x0000000500007308, 0x0000001000, "MUFU.RCP R0, R5"),
    (0x0000000600067308, 0x0000001000, "MUFU.RCP R6, R6"),
    (0x00000000000b7308, 0x0000001400, "MUFU.RSQ R11, R0"),
    (0x00000004000f7308, 0x0000000400, "MUFU.SIN R15, R4"),
    (0x00000000000d7308, 0x0000002000, "MUFU.SQRT R13, R0"),
    (0x0000000000137308, 0x0000002400, "MUFU.TANH R19, R0"),
    (0x0000000000007918, 0x0000000000, "NOP"),
    (0x00000000000b7919, 0x0000002500, "S2R R11, SR_CTAID.X"),
    (0x00000000000d7919, 0x0000002600, "S2R R13, SR_CTAID.Y"),
    (0x000000ff07007207, 0x0001000000, "SEL R0, R7, RZ, P2"),
    (0x0000000d020b7207, 0x0000000000, "SEL R11, R2, R13, P0"),
    (0x0000000500137219, 0x00000006ff, "SHF.L.U32 R19, R0, R5, RZ"),
    (0x0000000605067219, 0x00000006ff, "SHF.L.U32 R6, R5, R6, RZ"),
    (0x00000009ff0f7819, 0x0000011400, "SHF.R.S32.HI R15, RZ, 0x9, R0"),
    (0x00000005ff177219, 0x0000011400, "SHF.R.S32.HI R23, RZ, R5, R0"),
    (0x00000017ff007819, 0x0000011604, "SHF.R.U32.HI R0, RZ, 0x17, R4"),
    (0x00000000ff007219, 0x0000011605, "SHF.R.U32.HI R0, RZ, R0, R5"),
    (0x0e001f0000047f89, 0x00000e0000, "SHFL.BFLY PT, R4, R0, 0x10, 0x1f"),
    (0x0c201f0004047f89, 0x00000e0000, "SHFL.BFLY PT, R4, R4, 0x1, 0x1f"),
    (0x08a01f0005067f89, 0x00000e0000, "SHFL.DOWN PT, R6, R5, 0x5, 0x1f"),
    (0x00001f0904057589, 0x00000e0000, "SHFL.IDX PT, R5, R4, R9, 0x1f"),
    (0x00001fff06067589, 0x00000e0000, "SHFL.IDX PT, R6, R6, RZ, 0x1f"),
    (0x0000000d0a007986, 0x000c101904, "STG.E desc[UR4][R10.64], R13"),
    (0x0010000502007986, 0x000c101904, "STG.E desc[UR4][R2.64+0x1000], R5"),
    (0x0000000d00007388, 0x0000000800, "STS [R0], R13"),
    (0x0000000700007388, 0x0000000800, "STS [R0], R7"),
    (0x00000005000b7248, 0x0007fe0100, "VIMNMX.S32 R11, R0, R5, !PT"),
    (0x0000000500077248, 0x0003fe0100, "VIMNMX.S32 R7, R0, R5, PT"),
    (0x0000000500197248, 0x0003fe0000, "VIMNMX.U32 R25, R0, R5, PT"),
    (0x0000000500097248, 0x0007fe0000, "VIMNMX.U32 R9, R0, R5, !PT"),
    (0x0000000000077806, 0x00040e0100, "VOTE.ANY R7, PT, !P0"),
];

// Calibrated async, atomic and warp instruction words with the ABI descriptor in UR4.
const S3E_WORDS: &[(u64, u64, &str)] = &[
    (0x0000000004097fae, 0x000b981804, "LDGSTS.E.BYPASS.128 [R9], desc[UR4][R4.64]"),
    (0x00000000000079af, 0x0000000000, "LDGDEPBAR"),
    (0x000080000000791a, 0x0000000000, "DEPBAR.LE SB0, 0x0"),
    (0x0000000004098fae, 0x000b981804, "@!P0 LDGSTS.E.BYPASS.128 [R9], desc[UR4][R4.64]"),
    (0xff80000002097fae, 0x000b981804, "LDGSTS.E.BYPASS.128 [R9+-0x800], desc[UR4][R2.64]"),
    (0x0000080002097fae, 0x000b981804, "LDGSTS.E.BYPASS.128 [R9], desc[UR4][R2.64+-0x800]"),
    (0x0000000004097fae, 0x000b9a1404, "LDGSTS.E.64 [R9], desc[UR4][R4.64]"),
    (0x0000000004097fae, 0x000b9a1004, "LDGSTS.E [R9], desc[UR4][R4.64]"),
    (0x00000000080d7fae, 0x00081c1804, "LDGSTS.E.BYPASS.128.ZFILL [R13], desc[UR4][R8.64], P0"),
    (0x0040000108027fae, 0x000b9c1804, "LDGSTS.E.BYPASS.128.ZFILL [R2+0x400], desc[UR4][R8.64+0x1]"),
    (0x0000000004097fae, 0x000f981804, "LDGSTS.E.BYPASS.128 [R9], desc[UR4][R4.64], !PT"),
    (0x00000000080d7fae, 0x00081e1404, "LDGSTS.E.64.ZFILL [R13], desc[UR4][R8.64], P0"),
    (0x000080400000791a, 0x0000000000, "DEPBAR.LE SB0, 0x1"),
    (0x000080800000791a, 0x0000000000, "DEPBAR.LE SB0, 0x2"),
    (0x000081000000791a, 0x0000000000, "DEPBAR.LE SB0, 0x4"),
    (0x000082000000791a, 0x0000000000, "DEPBAR.LE SB0, 0x8"),
    (0x000084000000791a, 0x0000000000, "DEPBAR.LE SB0, 0x10"),
    (0x000088000000791a, 0x0000000000, "DEPBAR.LE SB0, 0x20"),
    (0x00008fc00000791a, 0x0000000000, "DEPBAR.LE SB0, 0x3f"),
    (0x800000000e0079a8, 0x00081ef104, "ATOMG.E.ADD.STRONG.GPU PT, R0, desc[UR4][R14.64], R0"),
    (0x800000000e0079a8, 0x00081ef304, "ATOMG.E.ADD.S32.STRONG.GPU PT, R0, desc[UR4][R14.64], R0"),
    (0x800000000e0079a3, 0x000c1ef304, "ATOMG.E.ADD.F32.FTZ.RN.STRONG.GPU PT, R0, desc[UR4][R14.64], R0"),
    (0x800000000e0079a8, 0x00089ef104, "ATOMG.E.MIN.STRONG.GPU PT, R0, desc[UR4][R14.64], R0"),
    (0x800000000e0079a8, 0x00089ef304, "ATOMG.E.MIN.S32.STRONG.GPU PT, R0, desc[UR4][R14.64], R0"),
    (0x800000000e0079a8, 0x00091ef104, "ATOMG.E.MAX.STRONG.GPU PT, R0, desc[UR4][R14.64], R0"),
    (0x800000000e0079a8, 0x00091ef304, "ATOMG.E.MAX.S32.STRONG.GPU PT, R0, desc[UR4][R14.64], R0"),
    (0x800000000e0079a8, 0x000c1ef104, "ATOMG.E.EXCH.STRONG.GPU PT, R0, desc[UR4][R14.64], R0"),
    (0x000000282a2973a9, 0x00001ee129, "ATOMG.E.CAS.STRONG.GPU PT, R41, [R42], R40, R41"),
    (0x000000151a15738c, 0x0000000000, "ATOMS.ADD R21, [R26], R21"),
    (0x000000151a15738c, 0x0000000200, "ATOMS.ADD.S32 R21, [R26], R21"),
    (0x000000151a15738c, 0x0000800000, "ATOMS.MIN R21, [R26], R21"),
    (0x000000151a15738c, 0x0000800200, "ATOMS.MIN.S32 R21, [R26], R21"),
    (0x000000151a15738c, 0x0001000000, "ATOMS.MAX R21, [R26], R21"),
    (0x000000151a15738c, 0x0001000200, "ATOMS.MAX.S32 R21, [R26], R21"),
    (0x000000151a15738c, 0x0004000000, "ATOMS.EXCH R21, [R26], R21"),
    (0x0000000a1919738d, 0x000000000b, "ATOMS.CAS R25, [R25], R10, R11"),
    (0x0000000000007348, 0x0003800000, "WARPSYNC R0"),
    (0x0000000000007948, 0x0003800000, "WARPSYNC.ALL"),
];

#[test]
fn test_s3e_isa_roundtrip_and_disasm() {
    for &(lo, hi, asm) in S3E_WORDS {
        let d = decode(SassWord { lo, hi }, 0).unwrap();
        let listing = disasm::text(&d);
        assert_eq!(listing.split_once("//").unwrap().0.trim(), asm);
        assert_eq!(sm120().encode_inst(&d.inst, 0, &[]).unwrap(), SassWord { lo, hi }, "{asm}");
        if matches!(d.inst.opc, Opc::Atomg { op: AtomOp::Cas, .. } | Opc::Atoms { op: AtomOp::Cas, .. }) {
            assert_eq!(d.inst.opc.widths().b, 2);
            assert!(!d.inst.opc.uses_desc());
            for bad in [1, 254] {
                assert!(sm120().encode_inst(&Inst { b: Src::Reg(bad), ..d.inst }, 0, &[]).is_err());
            }
        }
    }

    let mut copy = Inst::new(Opc::Ldgsts { width: MemWidth::B128, bypass: true, mode: LdgstsMode::Full, sm_off: 0, gm_off: 0 });
    copy.a = Some(2);
    copy.b = Src::Reg(4);
    let mut read = Inst::new(Opc::Ldg { width: MemWidth::B32, offset: 0 });
    read.a = Some(2);
    read.d = Some(4);
    let commit = Inst::new(Opc::Ldgdepbar);
    let wait = Inst::new(Opc::Depbar { bar: 0, count: 1 });
    for inst in [commit, wait] {
        for bad in [
            Inst { d: Some(0), ..inst }, Inst { a: Some(0), ..inst }, Inst { b: Src::Reg(0), ..inst },
            Inst { b: Src::Imm(0), ..inst }, Inst { c: Some(0), ..inst }, Inst { ps: Some((0, false)), ..inst },
            Inst { pd: Some(0), ..inst },
        ] {
            assert!(sm120().encode_inst(&bad, 0, &[]).is_err(), "accepted unexpected operands: {bad:?}");
        }
    }
    let b = Block { insts: vec![copy, commit, copy, commit, wait, read, Inst::new(Opc::Exit)] };
    for mode in MODES {
        let mut schedule = sched::schedule(std::slice::from_ref(&b), sm120(), mode).unwrap();
        sched::verify_schedule(&schedule, sm120()).unwrap();
        let code = &mut schedule[0].insts;
        let first = code.iter().position(|(i, _)| i.opc == copy.opc).unwrap();
        let preamble = &code[first - 3..first];
        for (i, c) in preamble {
            assert_eq!(sm120().encode_inst(i, 0, &[]).unwrap(), SassWord { lo: 0xffff_f984, hi: 0x800 });
            assert_eq!(*c, CtrlWord::default());
        }
        for (i, c) in code.iter() {
            assert_eq!(c.wait_mask & 1, 0);
            assert_eq!(c.wr_bar == 0, i.opc == Opc::Ldgdepbar);
            assert_ne!(c.rd_bar, 0);
        }
        let (_, ctrl) = code.iter_mut().find(|(i, _)| i.opc == read.opc).unwrap();
        ctrl.wr_bar = 0;
        assert!(sched::verify_schedule(&schedule, sm120()).is_err());
    }
}

fn async_copy_at(offset: i32) -> PhysInst {
    let opc = Opc::Ldgsts { width: MemWidth::B64, bypass: false, mode: LdgstsMode::Full, sm_off: offset, gm_off: offset };
    Inst { a: Some(2), b: Src::Reg(4), ..Inst::new(opc) }
}

#[test]
fn test_s3e_async_commit_fallthrough() {
    let commit = Inst::new(Opc::Ldgdepbar);
    let wait = Inst::new(Opc::Depbar { bar: 0, count: 0 });
    let blocks = [
        Block { insts: vec![async_copy_at(0), commit] },
        Block { insts: vec![async_copy_at(8), commit, wait, Inst::new(Opc::Exit)] },
    ];
    for mode in MODES {
        let mut s = sched::schedule(&blocks, sm120(), mode).unwrap();
        sched::verify_schedule(&s, sm120()).unwrap();
        if mode == SchedMode::DependencyGraph {
            let code = &s[1].insts;
            let k = code.iter().position(|(i, _)| *i == commit).unwrap();
            assert_eq!(code[k + 1].0, wait);
            assert_eq!(code[k].1.stall, 2, "intra-block DEPBAR needs only scoreboard setup");
        }
        let (last, ctrl) = s[0].insts.last_mut().unwrap();
        assert_eq!(*last, commit);
        assert!(ctrl.stall >= 4, "fallthrough can issue LDGSTS too early");
        ctrl.stall = 2;
        assert!(sched::verify_schedule(&s, sm120()).unwrap_err().contains("async commit stall pending at block end"));
    }
}

#[test]
fn test_s3e_async_commit_loop_back_edge() {
    let commit = Inst::new(Opc::Ldgdepbar);
    let branch = Inst { guard: Some((0, false)), ..Inst::new(Opc::Bra { target: 1 }) };
    let blocks = [
        Block { insts: vec![async_copy_at(0), commit] },
        Block { insts: vec![async_copy_at(8), commit, branch] },
        Block { insts: vec![Inst::new(Opc::Depbar { bar: 0, count: 0 }), Inst::new(Opc::Exit)] },
    ];
    for mode in MODES {
        let mut s = sched::schedule(&blocks, sm120(), mode).unwrap();
        sched::verify_schedule(&s, sm120()).unwrap();
        let code = &mut s[1].insts;
        let k = code.iter().position(|(i, _)| *i == commit).unwrap();
        assert_eq!(code[k + 1].0, branch);
        assert!(code[k].1.stall >= 4, "back-edge can transfer control too early");
        code[k].1.stall = 2;
        assert!(sched::verify_schedule(&s, sm120()).unwrap_err().contains("issued 2 cycles after LDGDEPBAR"));
    }
}

#[test]
fn test_s3e_async_warmup_dominates_both_arms() {
    let branch = Inst { guard: Some((0, false)), ..Inst::new(Opc::Bra { target: 2 }) };
    let arm = |offset| Block { insts: vec![async_copy_at(offset), Inst::new(Opc::Ldgdepbar),
        Inst::new(Opc::Depbar { bar: 0, count: 0 }), Inst::new(Opc::Exit)] };
    let blocks = [Block { insts: vec![branch] }, arm(0), arm(8)];
    let warmup = Inst { guard: Some((PT, true)), ..Inst::new(Opc::Lds { width: MemWidth::B32, offset: 0 }) };
    for mode in MODES {
        let s = sched::schedule(&blocks, sm120(), mode).unwrap();
        sched::verify_schedule(&s, sm120()).unwrap();
        let entry = &s[0].insts;
        let k = entry.iter().position(|(i, _)| *i == branch).unwrap();
        assert_eq!(entry[0].0.opc, Opc::Nop);
        assert_eq!(&entry[1..k], &[(warmup, CtrlWord::default()); 3]);
        assert_eq!([0, 1, 2].map(|b| s[b].insts.iter().filter(|(i, _)| *i == warmup).count()), [3, 0, 0]);
    }
}

fn sm120() -> &'static dyn SassIsa {
    isa_for(SassArch::Sm120).unwrap()
}

#[test]
fn sm120_s3c_opcode_encode_decode_golden_roundtrip() {
    // Full words from the driver, including scheduling and reuse flags.
    for (lo, hi, asm) in [
        (0x0000000400077309, 0x004e220000000000, "POPC R7, R4"),
        (0x000000080404723c, 0x004ff6000000080a, "HMMA.16816.F16 R4, R4, R8, R10"),
        (0x0000000004087237, 0x004ff60000405408, "IMMA.16816.S8.S8 R8, R4.ROW, R0.COL, R8"),
        (0x0000005c34587237, 0x004ff60000405cff, "IMMA.16832.S8.S8 R88, R52.ROW, R92.COL, RZ"),
        (0x00000002081c723c, 0x000fe6000000181c, "HMMA.16816.F32 R28, R8, R2, R28"),
        (0x0000000000177309, 0x004fe20000000000, "POPC R23, R0"),
        (0x0000888000047816, 0x040fe200000000ff, "PRMT R4, R0.reuse, 0x8880, RZ"),
        (0x0000000805097210, 0x001fca0007ffe009, "IADD3 R9, PT, PT, R5, R8, R9"),
        (0x0000000203037810, 0x000fc80007ffe002, "IADD3 R3, PT, PT, R3, 0x2, R2"),
        (0x00000006ff04723e, 0x000fe400000010ff, "F2FP.BF16.F32.PACK_AB R4, RZ, R6"),
        (0x00000005ff06723e, 0x000fe400000000ff, "F2FP.F16.F32.PACK_AB R6, RZ, R5"),
        (0x000000000508723e, 0x0c0fe200000000ff, "F2FP.F16.F32.PACK_AB R8, R5.reuse, R0.reuse"),
        (0x000000000509723e, 0x000fe200000010ff, "F2FP.BF16.F32.PACK_AB R9, R5, R0"),
        (0x20000000ff047230, 0x000fc40000004100, "HADD2.F32 R4, -RZ, R0.H0_H0"),
        (0x30000000ff057230, 0x000fe20000004100, "HADD2.F32 R5, -RZ, R0.H1_H1"),
        (0x00000006040c7216, 0x140fe20000000005, "PRMT R12, R4.reuse, R6, R5.reuse"),
        (0x0000000504087226, 0x1c0fe20000000006, "IDP.4A.U8.U8 R8, R4.reuse, R5.reuse, R6.reuse"),
        (0x0000000504097226, 0x1c0fe40000000606, "IDP.4A.S8.S8 R9, R4.reuse, R5.reuse, R6.reuse"),
        (0x00000005040a7226, 0x140fe40000000406, "IDP.4A.U8.S8 R10, R4.reuse, R5, R6.reuse"),
        (0x000200000002783b, 0x000e280000004100, "LDSM.16.MT88.2 R2, [R0+0x200]"),
        (0x00020000000c783b, 0x000e680000004200, "LDSM.16.MT88.4 R12, [R0+0x200]"),
        (0x000000000008783b, 0x000ee80000000200, "LDSM.16.M88.4 R8, [R0]"),
        (0x000000000004783b, 0x000f280000000100, "LDSM.16.M88.2 R4, [R0]"),
        (0x000000020c18723c, 0x004ff6000000181c, "HMMA.16816.F32 R24, R12, R2, R28"),
        (0x000000000002783b, 0x000e280000000000, "LDSM.16.M88 R2, [R0]"),
        (0x000200000000783b, 0x000e740000004000, "LDSM.16.MT88 R0, [R0+0x200]"),
        (0x000000020c18723c, 0x004ff6000004181c, "HMMA.16816.F32.BF16 R24, R12, R2, R28"),
        (0x0000000a0b0b7232, 0x008fe40000000000, "HMUL2 R11, R11, R10"),
    ] {
        let w = SassWord { lo, hi };
        let decoded = decode(w, 0).unwrap_or_else(|e| panic!("{asm}: {e}"));
        let encoded = sm120().encode_inst(&decoded.inst, 0, &[]).unwrap().with_ctrl(decoded.ctrl);
        assert_eq!(encoded, w, "{asm}");
        let listing = makepad_os_nv_sass::isa::disasm::text(&decoded);
        let operands = listing.split("//").next().unwrap().trim().replace("+0x0]", "]");
        assert_eq!(operands, asm.replace(".reuse", ""), "{asm}");

    }
}

#[test]
fn tex_sm120_driver_words() {
    // cuLink targeting sm_120 on the tex_sm120 cases groups lanes by handle in UR6.
    // The .B forms use a GPR instead. Compare the shared fields independently of
    // the handle slot, including both result registers and the split level code.
    const TEX_DRIVER_WORDS: &[(u64, u64, Option<TexLod>, u8, u8, u64)] = &[
        (0x20ff06ff04089f60, 0x02016200081e0f0a, Some(TexLod::Auto), 8, 4, 0x3000),
        (0x28ff06ff04089f60, 0x02016200081e0f0a, Some(TexLod::Zero), 8, 4, 0),
        (0x28ff060a080c9f60, 0x02016200089e0f0e, Some(TexLod::Lod), 12, 8, 0x3000),
        (0x20ff0610080c9f6c, 0x02016200081e0f0e, None, 12, 8, 0),
    ];
    let dim = TexDim::D2;
    for &(lo, hi, lod, dst, coords, dxy) in TEX_DRIVER_WORDS {
        let opc = match lod {
            Some(lod) => Opc::Tex { dim, lod, shadow: false },
            None => Opc::Txd { dim },
        };
        let i = PhysInst {
            opc, guard: Some((1, true)), d: Some(dst), a: Some(coords), b: Src::Reg(16),
            c: None, scales: None, pd: None, ps: None,
        };
        let w = sm120().encode_inst(&i, 0, &[]).unwrap();
        // UR6 -> no UR, Rb -> R16, 0xf60/0xf6c -> 0xd61/0xd6d.
        let bindless = ((lo ^ 0x201) & !(0xffff << 32)) | (0xff10 << 32);
        assert_eq!(w.lo, bindless, "{opc:?}");
        assert_eq!(w.hi & CTRL_FREE, (hi & CTRL_FREE) | dxy, "{opc:?}");
    }
}

#[test]
fn narrow_mma_driver_words_and_operands() {
    // Independent cuLink + nvdisasm measurements from sm120_probe narrow.
    // Compare the operand slots as well as both halves without scheduling bits.
    let check = |i: PhysInst, lo, hi, asm: &str| {
        let word = SassWord { lo, hi };
        assert_eq!(sm120().encode_inst(&i, 0, &[]).unwrap(), word, "{asm}");
        let decoded = decode(word, 0).unwrap();
        assert_eq!(decoded.inst, i);
        assert_eq!(disasm::text(&decoded).split("//").next().unwrap().trim(), asm);
        assert_eq!(i.opc.widths(), SlotWidths { d: 4, a: 4, b: 2, c: 4 });
        for bad in [Inst { a: Some(2), ..i }, Inst { b: Src::Reg(3), ..i },
            Inst { c: Some(254), ..i }, Inst { d: Some(1), ..i }] {
            assert!(sm120().encode_inst(&bad, 0, &[]).is_err());
        }
    };
    use Fp8::*;
    for (a, b, hi, asm) in [
        (E4M3, E4M3, 0x2c0c, "QMMA.16832.F32.E4M3.E4M3 R32, R32, R58, R12"),
        (E5M2, E5M2, 0xec0c, "QMMA.16832.F32.E5M2.E5M2 R32, R32, R58, R12"),
        (E4M3, E5M2, 0xac0c, "QMMA.16832.F32.E4M3.E5M2 R32, R32, R58, R12"),
        (E5M2, E4M3, 0x6c0c, "QMMA.16832.F32.E5M2.E4M3 R32, R32, R58, R12"),
    ] {
        let mut i = Inst::new(Opc::Hmma { kind: HmmaKind::Qmma { a, b } });
        (i.d, i.a, i.b, i.c) = (Some(32), Some(32), Src::Reg(58), Some(12));
        check(i, 0x0000003a2020727a, hi, asm);
        i.scales = Some(MmaScales { a: 0, b: 1, selector: ScaleSelector::Zero });
        assert!(sm120().encode_inst(&i, 0, &[]).is_err());
    }
    use BlockScale::*;
    use ScaleSelector::*;
    for (fmt, [d, a, b, c, sa, sb], selector, lo, hi, asm) in [
        (Ue4M3, [32,32,112,52,109,118], Zero, 0x77606d702020747f, 0x43e34,
            "OMMA.SF.16864.F32.E2M1.E2M1.UE4M3.4X R32, R32, R112, R52, R109, R118, URZ"),
        (Ue8M0, [16,76,16,72,105,4], Zero, 0x704069104c10747f, 0x83e48,
            "OMMA.SF.16864.F32.E2M1.E2M1.E8 R16, R76, R16, R72, R105, R4, URZ"),
        (Ue4M3, [24,24,14,44,116,121], Ur6, 0x6790740e1818747f, 0x4002c,
            "OMMA.SF.16864.F32.E2M1.E2M1.UE4M3.4X R24, R24, R14, R44, R116, R121, UR6"),
        (Ue8M0, [92,92,6,56,5,0], Ur6, 0x600005065c5c747f, 0x80038,
            "OMMA.SF.16864.F32.E2M1.E2M1.E8 R92, R92, R6, R56, R5, R0, UR6"),
    ] {
        let mut i = Inst::new(Opc::Hmma { kind: HmmaKind::Omma(fmt) });
        (i.d, i.a, i.b, i.c) = (Some(d), Some(a), Src::Reg(b), Some(c));
        assert!(sm120().encode_inst(&i, 0, &[]).is_err());
        i.scales = Some(MmaScales { a: sa, b: sb, selector });
        assert_eq!(i.reg_uses(), [(a, 4), (b, 2), (c, 4), (sa, 1), (sb, 1)]);
        check(i, lo, hi, asm);
    }
    assert!(decode(SassWord { lo: 0x37606d702020747f, hi: 0x43e34 }, 0).is_err());
}

#[test]
fn sm120_instruction_encode_decode_roundtrip_all_32_ops() {
    let isa = sm120();
    // 1. the driver's own words: decode, re-encode, same bits
    for &(lo, hi, text) in DRIVER_WORDS {
        let d = decode(SassWord { lo, hi }, 0x100).unwrap_or_else(|e| panic!("{text}: {e}"));
        let w = isa.encode_inst(&d.inst, 0x100, &[]).unwrap_or_else(|e| panic!("{text}: {e}"));
        assert_eq!((w.lo, w.hi & CTRL_FREE), (lo, hi), "{text}: re-encoded {:#018x} {:#012x}", w.lo, w.hi & CTRL_FREE);
    }
    assert_eq!(isa.encode_nop(CtrlWord::default()).lo, 0x7918);
    let self_bra = isa.encode_self_bra(0x40);
    assert_eq!((self_bra.lo, self_bra.hi & CTRL_FREE), (0xfffffffc00fc7947, 0x000000000383ffff), "BRA to itself");

    // 2. every opcode we emit, with every operand slot distinct, through encode -> decode
    let i = |opc: Opc, d: Option<u8>, a: Option<u8>, b: Src<u8>, c: Option<u8>| Inst { opc, guard: None, d, a, b, c, scales: None, pd: None, ps: None };
    let r = Src::Reg;
    let mut insts: Vec<PhysInst> = vec![
        i(Opc::Mov, Some(4), None, r(7), None),
        i(Opc::Mov, Some(5), None, Src::Imm(0x1337_beef), None),
        i(Opc::S2R(SpecialReg::TidX), Some(6), None, Src::Zero, None),
        i(Opc::S2R(SpecialReg::CgaCtaId), Some(6), None, Src::Zero, None),
        i(Opc::Ldc { offset: 0x394, wide: false }, Some(9), None, Src::Zero, None),
        i(Opc::Ldc { offset: 0x388, wide: true }, Some(10), None, Src::Zero, None),
        i(Opc::LdcuDesc { offset: 0x358 }, None, None, Src::Zero, None),
        i(Opc::IAdd { neg_a: false, neg_b: true, wide: false }, Some(3), Some(4), r(5), None),
        i(Opc::IAdd { neg_a: false, neg_b: false, wide: true }, Some(12), Some(14), r(16), None),
        i(Opc::IMad { signed: false }, Some(3), Some(4), r(5), Some(6)),
        i(Opc::IMadWide { signed: true }, Some(8), Some(3), Src::Imm(16), Some(10)),
        i(Opc::IMadHi { signed: false }, Some(3), Some(4), r(5), None),
        i(Opc::Lop3 { lut: 0x96 }, Some(3), Some(4), r(5), Some(6)),
        i(Opc::Shf(ShfKind::RightS32), Some(3), None, Src::Imm(9), Some(4)),
        i(Opc::Shf(ShfKind::LeftU32), Some(3), Some(4), r(5), None),
        i(Opc::IMnmx { signed: true, max: true }, Some(3), Some(4), r(5), None),
        i(Opc::Sel, Some(3), Some(4), r(5), None),
        i(Opc::FAdd { neg_a: true, neg_b: true, abs_a: false }, Some(3), Some(4), r(5), None),
        i(Opc::FMul { rz: true }, Some(3), Some(4), Src::Imm(0x3e22_f983), None),
        i(Opc::FFma { neg: true }, Some(3), Some(4), r(5), Some(6)),
        i(Opc::FMnmx { max: true }, Some(3), Some(4), r(5), None),
        i(Opc::FSel, Some(3), Some(4), r(5), None),
        i(Opc::I2F { signed: true }, Some(3), None, r(4), None),
        i(Opc::F2I { signed: false, rnd: Round::Trunc }, Some(3), None, r(4), None),
        i(Opc::Frnd(Round::Floor), Some(3), None, r(4), None),
        i(Opc::Mufu(MufuFn::Rsq), Some(3), None, r(4), None),
        i(Opc::Ldg { width: MemWidth::B128, offset: 0x30 }, Some(8), Some(2), Src::Zero, None),
        i(Opc::Ldg { width: MemWidth::S8, offset: -4 }, Some(8), Some(2), Src::Zero, None),
        i(Opc::Stg { width: MemWidth::B64, offset: 8 }, None, Some(2), r(6), None),
        i(Opc::Stg { width: MemWidth::U8, offset: 3 }, None, Some(2), r(6), None),
        i(Opc::Lds { width: MemWidth::B32, offset: 0x40 }, Some(3), Some(4), Src::Zero, None),
        i(Opc::Sts { width: MemWidth::B32, offset: 0x44 }, None, Some(4), r(5), None),
        i(Opc::Shfl { mode: ShflMode::Bfly, lane: Some(16), clamp: 31 }, Some(3), Some(4), Src::Zero, None),
        i(Opc::Shfl { mode: ShflMode::Idx, lane: None, clamp: 31 }, Some(3), Some(4), r(5), None),
        i(Opc::BarSync, None, None, Src::Zero, None),
        i(Opc::Bsync { bar: 3 }, None, None, Src::Zero, None),
        i(Opc::Exit, None, None, Src::Zero, None),
        i(Opc::Nop, None, None, Src::Zero, None),
    ];
    let mut cmp = i(Opc::ISetp { cmp: ICmp::Ge, signed: false, logic: PredLogic::Or }, None, Some(4), r(5), None);
    cmp.pd = Some(2);
    cmp.ps = Some((1, true));
    insts.push(cmp);
    let mut fcmp = i(Opc::FSetp { cmp: FCmp::Geu, logic: PredLogic::And, abs_a: true }, None, Some(4), Src::Imm(0x0080_0000), None);
    fcmp.pd = Some(3);
    insts.push(fcmp);
    let mut vote = i(Opc::Vote, Some(3), None, Src::Zero, None);
    vote.ps = Some((0, true));
    insts.push(vote);
    for k in [0, 4, 9] {
        insts[k].guard = Some((5, k == 4)); // guarded forms
    }
    let ctrl = CtrlWord { stall: 11, yield_hint: false, wr_bar: 2, rd_bar: 4, wait_mask: 0x29, reuse: 0 };
    let mut kinds = std::collections::HashSet::new();
    for inst in &insts {
        let w = isa.encode_inst(inst, 0x200, &[]).unwrap_or_else(|e| panic!("{inst:?}: {e}")).with_ctrl(ctrl);
        let d = decode(w, 0x200).unwrap_or_else(|e| panic!("{inst:?}: {e}"));
        assert_eq!(d.inst, *inst, "decode(encode(x)) != x");
        assert_eq!(d.ctrl, ctrl, "{inst:?}: control word");
        kinds.insert(std::mem::discriminant(&inst.opc));
    }
    // branches: a block's address in, the absolute address out
    let offsets = [0u32, 0x80, 0x1c0];
    for (opc, at, want) in [(Opc::Bra { target: 2 }, 0x40, 0x1c0), (Opc::Bra { target: 0 }, 0x150, 0), (Opc::Bssy { bar: 1, target: 1 }, 0x10, 0x80)] {
        let w = isa.encode_inst(&i(opc, None, None, Src::Zero, None), at, &offsets).unwrap();
        let d = decode(w, at).unwrap();
        assert!(matches!(d.inst.opc, Opc::Bra { target } | Opc::Bssy { target, .. } if target == want), "{opc:?} at {at:#x}: {:?}", d.inst.opc);
        kinds.insert(std::mem::discriminant(&opc));
    }
    assert!(kinds.len() >= 32, "{} opcode kinds", kinds.len());
    // the forms the generation does not encode are refused, never guessed
    assert!(isa.encode_inst(&i(Opc::Shf(ShfKind::LeftU32), Some(3), Some(4), Src::Imm(3), None), 0, &[]).is_err());
    assert!(isa.encode_inst(&i(Opc::FMnmx { max: false }, Some(3), Some(4), Src::Imm(3), None), 0, &[]).is_err());
}

fn nv_info_of(elf: &ElfView, name: &str) -> Vec<(u8, Vec<u8>)> {
    let s = elf.section(name).unwrap_or_else(|| panic!("no {name}"));
    parse_nv_info(elf.data(s)).unwrap().into_iter().map(|a| (a.attr, a.payload)).collect()
}

fn check_image(s: &CompiledSass) {
    let image = s.to_cubin().unwrap();
    let elf = ElfView::parse(&image).unwrap();
    assert_eq!(&image[..4], b"\x7fELF");
    assert_eq!(&image[4..9], &[2, 1, 1, 0x41, 8], "ELF64 LSB, CUDA OS ABI, ABI version 8");
    assert_eq!(u16::from_le_bytes([image[16], image[17]]), 2, "ET_EXEC");
    assert_eq!(u16::from_le_bytes([image[18], image[19]]), makepad_os_nv_sass::cubin::EM_CUDA);
    assert_eq!(u32::from_le_bytes(image[48..52].try_into().unwrap()), 0x0600_7804, "sm_120 flags");
    for sec in &elf.sections[1..] {
        assert!(sec.sh_type == 8 || sec.offset + sec.size <= image.len() as u64, "{} past the end", sec.name);
        assert!(sec.align <= 1 || sec.offset % sec.align == 0, "{} misaligned", sec.name);
        assert!((sec.link as usize) < elf.sections.len(), "{} links past the table", sec.name);
    }
    let text = elf.section(".text.kernel_main").unwrap();
    assert_eq!(elf.data(text), s.code_bytes().as_slice());
    assert_eq!(text.align, 128);
    // the driver refuses an image without both notes
    let cu = elf.section(".note.nv.cuinfo").expect(".note.nv.cuinfo");
    assert_eq!(elf.data(cu), makepad_os_nv_sass::cubin::cuinfo_note(120).as_slice());
    let tk = elf.section(".note.nv.tkinfo").expect(".note.nv.tkinfo");
    assert_eq!(elf.sections[cu.link as usize].name, ".note.nv.tkinfo");
    let tk = elf.data(tk);
    assert_eq!((u32::from_le_bytes(tk[8..12].try_into().unwrap()), &tk[12..24]), (2000, &b"NVIDIA Corp\0"[..]), "a type-2000 tool record");
    assert!(tk.windows(18).any(|w| w == b"makepad-os-nv-sass"), "the record names this compiler");
    let sym = elf.symbols.iter().position(|y| y.name == "kernel_main").unwrap();
    let k = &elf.symbols[sym];
    assert_eq!((k.info, k.other, k.size), (0x12, 0x10, s.code_bytes_len as u64), "STT_FUNC global, STO_CUDA_ENTRY");
    assert_eq!(elf.sections[k.shndx as usize].name, ".text.kernel_main");
    assert_eq!(text.info as usize, sym, ".text info names the kernel symbol");

    // .nv.info: the register count, no frame, no stack
    let info = nv_info_of(&elf, ".nv.info");
    let pair = |v: u32| [(sym as u32).to_le_bytes(), v.to_le_bytes()].concat();
    assert!(info.contains(&(eiattr::REGCOUNT, pair(s.reg_count as u32))));
    assert!(info.contains(&(eiattr::FRAME_SIZE, pair(0))) && info.contains(&(eiattr::MIN_STACK_SIZE, pair(0))));
    // .nv.info.kernel_main: the parameter bank, its size, every parameter word, the exits
    let ki = nv_info_of(&elf, ".nv.info.kernel_main");
    let one = |a: u8| ki.iter().filter(|(x, _)| *x == a).map(|(_, p)| p.clone()).collect::<Vec<_>>();
    let exits: Vec<u32> = one(eiattr::EXIT_INSTR_OFFSETS)[0].chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    assert_eq!(exits, s.exit_offsets);
    for &e in &exits {
        assert_eq!(decode(s.words[e as usize / 16], e).unwrap().inst.opc, Opc::Exit, "exit record at {e:#x}");
    }
    if s.param_size > 0 {
        let pc = &one(eiattr::PARAM_CBANK)[0];
        assert_eq!(u16::from_le_bytes([pc[4], pc[5]]), 0x380);
        assert_eq!(u16::from_le_bytes([pc[6], pc[7]]) as u32, s.param_size);
        let covered: u32 = one(eiattr::KPARAM_INFO).iter().map(|p| u32::from_le_bytes(p[8..12].try_into().unwrap()) >> 18).sum();
        assert_eq!(covered, s.param_size, "KPARAM records cover the block");
    }
    assert_eq!(!one(eiattr::NUM_BARRIERS).is_empty(), s.barrier_count > 0);
    let constant = elf.section(".nv.constant0.kernel_main").unwrap();
    assert_eq!(constant.size, 0x380 + s.param_size as u64);
    match elf.section(".nv.shared.kernel_main") {
        Some(sh) => {
            assert_eq!(sh.sh_type, 8, "NOBITS");
            assert_eq!(sh.size, 0x400 + s.static_shared_bytes as u64, "the reserved window plus the kernel's own");
        }
        None => assert_eq!(s.static_shared_bytes, 0),
    }
}

#[test]
fn cubin_elf64_structural_and_eiattr_validator() {
    check_image(&canary(0x1337_beef, SchedMode::DependencyGraph).unwrap());
    let all = all_kernels().unwrap();
    for name in ["vec_add", "row_sum", "norm", "multi_width"] {
        check_image(&kernel(&all, name).sass(CompileOptions::default()).unwrap());
    }
    // the reader refuses a broken image
    let mut overflow = canary(1, SchedMode::DependencyGraph).unwrap().to_cubin().unwrap();
    overflow[0x28..0x30].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(ElfView::parse(&overflow).is_err(), "overflowing section header offset");
    let mut bad = canary(1, SchedMode::DependencyGraph).unwrap().to_cubin().unwrap();
    bad.truncate(bad.len() / 2);
    assert!(ElfView::parse(&bad).is_err());
}

#[test]
fn qmd_abi_cbuf0_packing_matches_compute_layout() {
    let all = all_kernels().unwrap();
    for k in &all {
        let s = k.sass(CompileOptions::default()).unwrap();
        let d = s.to_qmd_desc().unwrap();
        let (_, ptx_layout) = k.ptx().unwrap();
        assert_eq!((d.param_cbank_offset, d.param_size), (0x380, ptx_layout.push_size), "{}", k.name);
        assert_eq!((d.ntid_offsets, d.nctaid_offsets), ([0x360, 0x364, 0x368], [0x370, 0x374, 0x378]));
        assert!(d.cbuf0_size % 256 == 0 && d.cbuf0_size >= 0x380 + d.param_size);
        assert_eq!(d.shared_bytes_total, 0x400 + s.static_shared_bytes + s.dynamic_shared_bytes);
        assert_eq!((d.reg_count, d.workgroup, &d.exit_offsets), (s.reg_count, ptx_layout.workgroup, &s.exit_offsets));
        assert_eq!(d.code_bytes_len as usize, s.code_bytes().len());

        // every slot by name, distinct values: the same block as the PTX launch packs
        let values: Vec<(String, u64)> = ptx_layout.slots.iter().enumerate()
            .map(|(n, slot)| (slot.name.to_string(), if slot.size == 8 { 0x7f00_0000_1000 + 0x100 * n as u64 } else { 0xa5a5_0000 + n as u64 }))
            .collect();
        let named: Vec<(&str, u64)> = values.iter().map(|(n, v)| (n.as_str(), *v)).collect();
        let mut w = Cbuf0Writer::new(&d);
        w.write_grid_meta([7, 2, 1]).unwrap();
        w.write_params(&s.layout, &named.iter().map(|(n, v)| (LiveId::from_str(n), *v)).collect::<Vec<_>>()).unwrap();
        assert_eq!(w.param_block(), pack_params(&ptx_layout, &named).as_slice(), "{}", k.name);
        let word = |at: usize| u32::from_le_bytes(w.bytes()[at..at + 4].try_into().unwrap());
        assert_eq!([word(0x360), word(0x364), word(0x368)], s.workgroup);
        assert_eq!([word(0x370), word(0x374), word(0x378)], [7, 2, 1]);
        assert_eq!(w.bytes().len(), d.cbuf0_size as usize);
        // writes past the block are refused
        assert!(w.write_param_bytes(d.param_size, &[1]).is_err());
        assert!(w.write_slot(&s.layout, LiveId::from_str("no_such_slot"), 0).is_err());
    }
    // a HAL root-data block lands verbatim
    let s = kernel(&all, "norm").sass(CompileOptions::default()).unwrap();
    let d = s.to_qmd_desc().unwrap();
    let mut w = Cbuf0Writer::new(&d);
    let root = makepad_os_core::gpu_types::RootData::from_bytes(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
    w.write_root_data(8, &root).unwrap();
    assert_eq!(&w.param_block()[8..16], &[1, 2, 3, 4, 5, 6, 7, 8]);
}

// ---- hand-built machine IR -------------------------------------------------------------------

struct Mb {
    m: MirFunc,
}
impl Mb {
    fn new() -> Mb {
        Mb { m: MirFunc::default() }
    }
    fn v(&mut self, size: u8) -> VRef {
        VRef { v: self.m.vreg(size), c: 0 }
    }
    fn def(&mut self, opc: Opc, a: Option<VRef>, b: Src<VRef>, c: Option<VRef>) -> (VRef, MNode) {
        let d = self.v(opc.widths().d);
        (d, self.inst(opc, Some(d), a, b, c))
    }
    fn inst(&mut self, opc: Opc, d: Option<VRef>, a: Option<VRef>, b: Src<VRef>, c: Option<VRef>) -> MNode {
        let mut i: MInst = Inst::new(opc);
        (i.d, i.a, i.b, i.c) = (d, a, b, c);
        MNode::Inst(i)
    }
    /// `x >= k` as a 0/1 register: ISETP then SEL.
    fn ge(&mut self, x: VRef, k: u32, out: &mut Vec<MNode>) -> VRef {
        let p = self.m.pred();
        let mut cmp: MInst = Inst::new(Opc::ISetp { cmp: ICmp::Ge, signed: false, logic: PredLogic::And });
        (cmp.a, cmp.b, cmp.pd) = (Some(x), Src::Imm(k), Some(p));
        out.push(MNode::Inst(cmp));
        let d = self.v(1);
        let mut sel: MInst = Inst::new(Opc::Sel);
        (sel.d, sel.a, sel.b, sel.ps) = (Some(d), None, Src::Imm(1), Some((p, true)));
        out.push(MNode::Inst(sel));
        d
    }
}

/// Nested `if` in a loop with `break`, `continue` and an early `return`, then an `if`/`else`.
fn control_flow_mir() -> MirFunc {
    let mut b = Mb::new();
    let mut body = Vec::new();
    let (tid, n) = b.def(Opc::S2R(SpecialReg::TidX), None, Src::Zero, None);
    body.push(n);
    let (k, n) = b.def(Opc::Mov, None, Src::Reg(tid), None);
    body.push(n);
    let mut lbody = Vec::new();
    let c1 = b.ge(k, 40, &mut lbody);
    lbody.push(MNode::If { cond: c1, then_: vec![MNode::Break], else_: vec![] });
    let c2 = b.ge(k, 7, &mut lbody);
    let mut inner = Vec::new();
    let c3 = b.ge(k, 30, &mut inner);
    inner.push(MNode::If { cond: c3, then_: vec![MNode::Return], else_: vec![MNode::Continue] });
    lbody.push(MNode::If { cond: c2, then_: inner, else_: vec![] });
    let n = b.inst(Opc::IAdd { neg_a: false, neg_b: false, wide: false }, Some(k), Some(k), Src::Imm(3), None);
    lbody.push(n);
    let n = b.inst(Opc::IAdd { neg_a: false, neg_b: false, wide: false }, Some(k), Some(k), Src::Imm(1), None);
    body.push(MNode::Loop { body: lbody, cont: vec![n] });
    let c4 = b.ge(k, 2, &mut body);
    let (x, then_n) = b.def(Opc::Mov, None, Src::Imm(5), None);
    let else_n = b.inst(Opc::Mov, Some(x), None, Src::Imm(6), None);
    body.push(MNode::If { cond: c4, then_: vec![then_n], else_: vec![else_n] });
    let (addr, n) = b.def(Opc::Ldc { offset: 0x380, wide: true }, None, Src::Zero, None);
    body.insert(0, n);
    body.insert(0, b.inst(Opc::LdcuDesc { offset: 0x358 }, None, None, Src::Zero, None));
    let n = b.inst(Opc::Stg { width: MemWidth::B32, offset: 0 }, None, Some(addr), Src::Reg(x), None);
    body.push(n);
    b.m.body = body;
    b.m
}

/// Immediate dominators by the iterative data-flow method over `successors`.
fn dominators<R: Copy, P: Copy>(blocks: &[Block<Inst<R, P>>]) -> Vec<Vec<bool>> {
    let n = blocks.len();
    let mut reach = vec![false; n];
    let mut stack = vec![0];
    while let Some(i) = stack.pop() {
        if !std::mem::replace(&mut reach[i], true) {
            stack.extend(successors(blocks, i));
        }
    }
    let mut preds = vec![Vec::new(); n];
    for i in (0..n).filter(|&i| reach[i]) {
        for s in successors(blocks, i) {
            preds[s].push(i);
        }
    }
    let mut dom = vec![vec![true; n]; n];
    dom[0] = (0..n).map(|j| j == 0).collect();
    loop {
        let mut changed = false;
        for i in 1..n {
            let mut d = vec![!preds[i].is_empty(); n];
            for &p in &preds[i] {
                for j in 0..n {
                    d[j] &= dom[p][j];
                }
            }
            d[i] = true;
            if d != dom[i] {
                dom[i] = d;
                changed = true;
            }
        }
        if !changed {
            return dom;
        }
    }
}

fn check_reconvergence<R: Copy, P: Copy>(name: &str, blocks: &[Block<Inst<R, P>>]) -> u8 {
    let used = cf_reconv::verify_reconvergence(blocks).unwrap_or_else(|e| panic!("{name}: {e}"));
    let dom = dominators(blocks);
    for (bi, b) in blocks.iter().enumerate() {
        for inst in &b.insts {
            if let Opc::Bssy { bar, target } = inst.opc {
                let t = target as usize;
                assert!(matches!(blocks[t].insts.first().map(|i| i.opc), Some(Opc::Bsync { bar: b2 }) if b2 == bar), "{name}: BSSY B{bar} target starts with its BSYNC");
                assert!(dom[t][bi], "{name}: the BSSY of B{bar} (block {bi}) dominates its BSYNC (block {t})");
            }
        }
    }
    used
}

#[test]
fn cf_reconv_nested_if_loop_early_return_dominance() {
    let flat = cf_reconv::flatten(control_flow_mir()).unwrap();
    let used = check_reconvergence("hand-built", &flat.blocks);
    assert!(used >= 3, "loop, nested ifs: {used} barriers");
    assert!(flat.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i.opc, Opc::Bra { target } if (target as usize) < flat.blocks.len() / 2)), "a backward branch");
    // the real kernels: nested regions, loops and early returns
    let all = all_kernels().unwrap();
    for name in ["branch_loop", "silu", "row_sum", "norm"] {
        let (ir, entry, layout) = kernel(&all, name).sass_inputs().unwrap();
        let flat = cf_reconv::flatten(lower_ir(&ir, entry, &layout, SassArch::Sm120).unwrap()).unwrap();
        let used = check_reconvergence(name, &flat.blocks);
        assert!(name != "branch_loop" || used >= 2, "branch_loop nests deeper than {used}");
    }
    // the verifier refuses a region whose BSYNC is gone, and a barrier re-opened inside itself
    let mut broken = flat.blocks.clone();
    let t = broken.iter().flat_map(|b| &b.insts).find_map(|i| if let Opc::Bssy { target, .. } = i.opc { Some(target as usize) } else { None }).unwrap();
    broken[t].insts.remove(0);
    assert!(cf_reconv::verify_reconvergence(&broken).is_err(), "a missing BSYNC passes");
    let mut reopened = flat.blocks.clone();
    let (bi, ii) = reopened.iter().enumerate().find_map(|(bi, b)| b.insts.iter().position(|i| matches!(i.opc, Opc::Bssy { .. })).map(|ii| (bi, ii))).unwrap();
    let dup = reopened[bi].insts[ii];
    reopened[bi].insts.insert(ii + 1, dup);
    assert!(cf_reconv::verify_reconvergence(&reopened).is_err(), "a re-opened barrier passes");
    // more than 16 nested regions is an error, not a silent wrap
    let mut b = Mb::new();
    let mut node = vec![b.inst(Opc::Nop, None, None, Src::Zero, None)];
    for _ in 0..17 {
        let mut pre = Vec::new();
        let (t, n) = b.def(Opc::S2R(SpecialReg::TidX), None, Src::Zero, None);
        pre.push(n);
        let c = b.ge(t, 1, &mut pre);
        pre.push(MNode::If { cond: c, then_: node, else_: vec![] });
        node = pre;
    }
    b.m.body = node;
    assert!(cf_reconv::flatten(b.m).and_then(|f| cf_reconv::verify_reconvergence(&f.blocks).map(|_| ())).is_err(), "17 nested regions");
}

/// Physical registers `[base, base + size)` of each live vreg; checks overlapping intervals
/// never share one.
fn assert_no_interference(name: &str, f: &FlatFunc<MInst>, a: &regalloc::Allocation) {
    let vsize = &f.vsize;
    let insts: Vec<_> = f.blocks.iter().flat_map(|b| &b.insts).collect();
    let live: Vec<(usize, (u32, u32), u8)> = a.intervals.iter().enumerate().filter_map(|(v, iv)| Some((v, (*iv)?, a.base[v]?))).collect();
    for (i, &(v, (s0, e0), b0)) in live.iter().enumerate() {
        for &(w, (s1, e1), b1) in &live[i + 1..] {
            let copy = |dst, src, pos: u32| {
                insts.get(pos as usize).is_some_and(|i| {
                    i.opc == Opc::Mov
                        && i.guard.is_none()
                        && i.d == Some(VRef { v: dst as u32, c: 0 })
                        && i.b == Src::Reg(VRef { v: src as u32, c: 0 })
                        && vsize[dst] == 1
                        && vsize[src] == 1
                })
            };
            if (e0 == s1 && copy(w, v, s1)) || (e1 == s0 && copy(v, w, s0)) {
                continue;
            }
            if s0 <= e1 && s1 <= e0 {
                let (r0, r1) = (b0..b0 + vsize[v], b1..b1 + vsize[w]);
                assert!(r0.end <= r1.start || r1.end <= r0.start, "{name}: v{v} R{b0} and v{w} R{b1} live together on the same register");
            }
        }
    }
}

/// The live sm_120 rule (a kernel touching either of the top two registers of its declared count
/// faults, ILLEGAL_INSTRUCTION): the count is exactly round_up(highest + 1 + 2, 8), and declaring
/// highest + 1 or highest + 2 (silu's and multi_width's R12..R15 under 16) is refused.
fn check_reserved_top(name: &str, vf: &FlatFunc<MInst>, pf: &FlatFunc<PhysInst>, a: &regalloc::Allocation) {
    let high = pf.blocks.iter().flat_map(|b| &b.insts).flat_map(|i| {
        let w = i.opc.widths();
        [(i.d, w.d), (i.a, w.a), (i.b.reg().copied(), w.b), (i.c, w.c)].into_iter().filter_map(|(r, n)| r.filter(|&r| r != RZ).map(|r| r as usize + n as usize))
    }).max().unwrap_or(0);
    assert_eq!(a.reg_count as usize, (high + 2).div_ceil(8) * 8, "{name}: R0..R{} declares {}", high as i64 - 1, a.reg_count);
    for tight in [high, high + 1] {
        if tight == 0 {
            continue;
        }
        let bad = regalloc::Allocation { base: a.base.clone(), intervals: a.intervals.clone(), reg_count: tight as u8 };
        assert!(regalloc::verify_regalloc(vf, pf, &bad, 2).is_err(), "{name}: reg_count {tight} with R{} in use passes", high - 1);
    }
}

#[test]
fn regalloc_aligned_pairs_quads_and_loop_liveness() {
    // an address pair, a 128-bit load, a value carried around a loop
    let mut b = Mb::new();
    let mut body = vec![b.inst(Opc::LdcuDesc { offset: 0x358 }, None, None, Src::Zero, None)];
    let (_, n) = b.def(Opc::S2R(SpecialReg::TidX), None, Src::Zero, None); // shifts the pair off R0
    body.push(n);
    let (addr, n) = b.def(Opc::Ldc { offset: 0x380, wide: true }, None, Src::Zero, None);
    body.push(n);
    let (q, n) = b.def(Opc::Ldg { width: MemWidth::B128, offset: 0 }, Some(addr), Src::Zero, None);
    body.push(n);
    let (acc, n) = b.def(Opc::Mov, None, Src::Imm(0), None);
    body.push(n);
    let (k, n) = b.def(Opc::Mov, None, Src::Imm(0), None);
    body.push(n);
    let mut lb = Vec::new();
    let c = b.ge(k, 4, &mut lb);
    lb.push(MNode::If { cond: c, then_: vec![MNode::Break], else_: vec![] });
    let (t, n) = b.def(Opc::FMul { rz: false }, Some(VRef { c: 1, ..q }), Src::Imm(0x4000_0000), None);
    lb.push(n);
    lb.push(b.inst(Opc::FAdd { neg_a: false, neg_b: false, abs_a: false }, Some(acc), Some(acc), Src::Reg(t), None));
    lb.push(b.inst(Opc::IAdd { neg_a: false, neg_b: false, wide: false }, Some(k), Some(k), Src::Imm(1), None));
    body.push(MNode::Loop { body: lb, cont: vec![] });
    body.push(b.inst(Opc::Stg { width: MemWidth::B32, offset: 0 }, None, Some(addr), Src::Reg(acc), None));
    body.push(b.inst(Opc::Stg { width: MemWidth::B128, offset: 16 }, None, Some(addr), Src::Reg(q), None));
    b.m.body = body;
    let flat = regalloc::dce(cf_reconv::flatten(b.m).unwrap());
    let res = sm120().reserved_top_regs();
    assert_eq!(res, 2);
    let (phys, a) = regalloc::allocate(&flat, 64, 8, res).unwrap();
    regalloc::verify_regalloc(&flat, &phys, &a, res).unwrap();
    check_reserved_top("hand-built", &flat, &phys, &a);
    assert_eq!(a.base[addr.v as usize].unwrap() % 2, 0, "pair aligned");
    assert_eq!(a.base[q.v as usize].unwrap() % 4, 0, "quad aligned");
    assert_eq!(a.reg_count % 8, 0, "granularity");
    // loop liveness: what the loop reads after a back edge stays live over the whole loop
    let back = flat.blocks.iter().enumerate().find_map(|(bi, b)| match b.insts.last()?.opc {
        Opc::Bra { target } if (target as usize) <= bi => Some((target as usize, bi)),
        _ => None,
    }).expect("the loop's back edge");
    let pos: Vec<u32> = flat.blocks.iter().scan(0u32, |p, b| { let s = *p; *p += b.insts.len() as u32; Some(s) }).collect();
    let (head, tail) = (pos[back.0], pos[back.1] + flat.blocks[back.1].insts.len() as u32 - 1);
    for v in [acc, k, q, addr] {
        let (s, e) = a.intervals[v.v as usize].unwrap();
        assert!(s <= head && e >= tail, "v{} [{s}, {e}] covers the loop [{head}, {tail}]", v.v);
    }
    assert_no_interference("hand-built", &flat, &a);
    // the verifier refuses an allocation that puts a loop temporary on the carried value
    let mut clash = phys.clone();
    let acc_reg = a.base[acc.v as usize].unwrap();
    let fmul = clash.blocks.iter_mut().flat_map(|b| b.insts.iter_mut()).find(|i| matches!(i.opc, Opc::FMul { .. })).unwrap();
    fmul.d = Some(acc_reg);
    assert!(regalloc::verify_regalloc(&flat, &clash, &a, res).is_err(), "a clobbered loop-carried register passes");
    // a budget too small is an error (no spilling), never a wrong allocation
    assert!(regalloc::allocate(&flat, 4, 8, res).is_err());
    // the declared count: highest used + 1 + 2 reserved, a granularity multiple, within max_regs
    let empty = regalloc::dce(cf_reconv::flatten(MirFunc::default()).unwrap());
    assert_eq!(regalloc::allocate(&empty, 128, 8, res).unwrap().1.reg_count, 8, "an EXIT-only kernel declares 0 + 2 -> 8");
    assert!(regalloc::allocate(&empty, 4, 8, res).is_err(), "max_regs 4 rounds down to no budget");
    for max in [128u8, 254, 255] {
        let (p, a) = regalloc::allocate(&flat, max, 8, res).unwrap();
        regalloc::verify_regalloc(&flat, &p, &a, res).unwrap();
        assert!(a.reg_count <= max && (a.reg_count % 8 == 0 || a.reg_count == 255), "max_regs {max}: reg_count {}", a.reg_count);
    }

    // every kernel
    for k in &all_kernels().unwrap() {
        let (ir, entry, layout) = k.sass_inputs().unwrap();
        let flat = regalloc::dce(cf_reconv::flatten(lower_ir(&ir, entry, &layout, SassArch::Sm120).unwrap()).unwrap());
        let (phys, a) = regalloc::allocate(&flat, 128, 8, res).unwrap();
        regalloc::verify_regalloc(&flat, &phys, &a, res).unwrap_or_else(|e| panic!("{}: {e}", k.name));
        check_reserved_top(&k.name, &flat, &phys, &a);
        assert_no_interference(&k.name, &flat, &a);
        for (v, &size) in flat.vsize.iter().enumerate() {
            if let Some(base) = a.base[v] {
                assert_eq!(base % size, 0, "{}: v{v} of {size} at R{base}", k.name);
            }
        }
    }
}

#[test]
fn test_p1_verify_regalloc_rejects_out_of_tuple_wide_operand() {
    let mut m = Mb::new();
    let (word, mv) = m.def(Opc::Mov, None, Src::Imm(17), None);
    let st = m.inst(Opc::Sts { width: MemWidth::B32, offset: 0 }, None, None, Src::Reg(word), None);
    m.m.body = vec![mv, st];
    let mut vf = cf_reconv::flatten(m.m).unwrap();
    let (mut pf, a) = regalloc::allocate(&vf, 32, 8, 2).unwrap();
    assert_eq!(a.base[word.v as usize], Some(0));
    let wide = Opc::Sts { width: MemWidth::B64, offset: 0 };
    vf.blocks[0].insts[1].opc = wide;
    pf.blocks[0].insts[1].opc = wide;
    assert!(regalloc::verify_regalloc(&vf, &pf, &a, 2).unwrap_err().contains("exceeds tuple vsize 1"));
}

#[test]
fn test_p1_coopmat_store_scaled_and_filled_gathers_pairs() {
    let src = r#"{
        tile: {
            workgroup_size: 32
            C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
            dst: shader.buffer_rw(f32)
            main: fn() {
                coopmat_store(coopmat_scale(coopmat_fill(self.C, 1.0), 0.5), self.dst[0], 16, 0)
            }
        }
    }"#;
    let kernels = compile_splash(src, &["tile"]).unwrap();
    for mode in MODES {
        let s = kernels[0].sass(CompileOptions { sched_mode: mode, ..Default::default() }).unwrap();
        assert!(s.words.iter().any(|&w| matches!(decode(w, 0).unwrap().inst.opc, Opc::Stg { width: MemWidth::B64, .. })));
    }
}

#[test]
fn test_p1_subgroup_first_uses_ctz_activemask() {
    let src = r#"{
        first: {
            workgroup_size: 32
            dst: shader.buffer_rw(u32)
            main: fn() {
                let x = local_id().x
                if x >= 7 { self.dst[x] = subgroup_first(x) }
            }
        }
    }"#;
    let s = compile_splash(src, &["first"]).unwrap()[0].sass(Default::default()).unwrap();
    let code: Vec<_> = s.words.iter().map(|&w| decode(w, 0).unwrap().inst).collect();
    assert!(code.iter().any(|i| i.opc == Opc::Vote));
    assert!(code.iter().any(|i| i.opc == Opc::Popc));
    assert!(code.iter().any(|i| matches!(i.opc, Opc::Shfl { mode: ShflMode::Idx, lane: None, .. }) && i.b.reg().is_some()));
}

fn scheduled(k: &SplashKernel, mode: SchedMode) -> (FlatFunc<PhysInst>, sched::Scheduled) {
    let (ir, entry, layout) = k.sass_inputs().unwrap();
    let flat = regalloc::dce(cf_reconv::flatten(lower_ir(&ir, entry, &layout, SassArch::Sm120).unwrap()).unwrap());
    let (phys, _) = regalloc::allocate(&flat, 128, 8, sm120().reserved_top_regs()).unwrap();
    let s = sched::schedule(&phys.blocks, sm120(), mode).unwrap();
    (phys, s)
}

#[test]
fn sm120_result_and_branch_guard_stalls() {
    let check = |producer: PhysInst, consumer: PhysInst, cycles| {
        let block = Block { insts: vec![producer, consumer] };
        let mut s = sched::schedule(&[block], sm120(), SchedMode::DependencyGraph).unwrap();
        sched::verify_schedule(&s, sm120()).unwrap();
        let code = &mut s[0].insts;
        assert_eq!((code[0].0, code[1].0), (producer, consumer));
        assert_eq!(code[0].1.stall, cycles, "{:?} -> {:?}", producer.opc, consumer.opc);
        code[0].1.stall -= 1;
        assert!(sched::verify_schedule(&s, sm120()).is_err());
    };
    let mut add = PhysInst::new(Opc::FAdd { neg_a: false, neg_b: false, abs_a: false });
    (add.d, add.a, add.b) = (Some(4), Some(0), Src::Reg(1));
    let mut shift = PhysInst::new(Opc::Shf(ShfKind::RightU32));
    (shift.d, shift.b, shift.c) = (Some(2), Src::Imm(23), Some(4));
    check(add, shift, 6);

    let mut wide = PhysInst::new(Opc::IMadWide { signed: false });
    (wide.d, wide.a, wide.b, wide.c) = (Some(4), Some(0), Src::Imm(4), Some(6));
    check(wide, shift, 7);
    check(wide, Inst { c: Some(5), ..shift }, 7);

    let branch = Inst { guard: Some((0, false)), ..Inst::new(Opc::Bra { target: 0 }) };
    for opc in [
        Opc::FSetp { cmp: FCmp::Eq, logic: PredLogic::And, abs_a: false },
        Opc::ISetp { cmp: ICmp::Eq, signed: false, logic: PredLogic::And },
    ] {
        let compare = Inst { pd: Some(0), a: Some(1), b: Src::Reg(2), ..Inst::new(opc) };
        check(compare, branch, 14);
    }
}

#[test]
fn guarded_load_preserves_the_previous_destination_definition() {
    // Loads have priority over independent moves. Lanes skipping this load need the old R5.
    let fallback = Inst { d: Some(5), b: Src::Imm(42), ..Inst::new(Opc::Mov) };
    let mut load = PhysInst::new(Opc::Ldg { width: MemWidth::B64, offset: 0 });
    (load.guard, load.d, load.a) = (Some((0, true)), Some(4), Some(2));
    let read = Inst { d: Some(6), b: Src::Reg(5), ..Inst::new(Opc::Mov) };
    let block = Block { insts: vec![fallback, load, read] };
    let s = sched::schedule(&[block], sm120(), SchedMode::DependencyGraph).unwrap();
    sched::verify_schedule(&s, sm120()).unwrap();
    let code = &s[0].insts;
    assert_eq!([0, 1, 2].map(|i| code[i].0), [fallback, load, read]);
    assert_eq!(code[0].1.stall, 6);
    assert_eq!(code[2].1.wait_mask, 1 << code[1].1.wr_bar);
}

#[test]
fn scoreboard_scheduler_hazard_audit_conservative_and_depgraph() {
    let isa = sm120();
    for k in &all_kernels().unwrap() {
        let mut stalls = [0u32; 2];
        for (m, mode) in MODES.into_iter().enumerate() {
            let (phys, s) = scheduled(k, mode);
            sched::verify_schedule(&s, isa).unwrap_or_else(|e| panic!("{} {mode:?}: {e}", k.name));
            let flat: Vec<&(PhysInst, CtrlWord)> = s.iter().flat_map(|b| &b.insts).collect();
            assert_eq!(flat.iter().filter(|(i, _)| i.opc != Opc::Nop).count(), phys.blocks.iter().map(|b| b.insts.len()).sum::<usize>(), "{}: the scheduler keeps every instruction", k.name);
            stalls[m] = flat.iter().map(|(_, c)| c.stall as u32).sum();
            for (i, c) in &flat {
                assert!(c.wr_bar == SB_NONE || c.wr_bar < 6, "{}: SB{}", k.name, c.wr_bar);
                assert!(c.wr_bar == SB_NONE || i.opc.is_var_latency(), "{}: a scoreboard on fixed-latency {:?}", k.name, i.opc);
                if mode == SchedMode::Conservative {
                    assert_eq!((c.stall, c.wait_mask), (15, 0x3f), "{} conservative: {:?}", k.name, i.opc);
                }
            }
            // the verifier refuses a dropped wait and a shortened stall
            if mode == SchedMode::DependencyGraph {
                let mut dropped = s.clone();
                let at = dropped.iter().enumerate().flat_map(|(b, bl)| bl.insts.iter().enumerate().skip(1).map(move |(j, x)| (b, j, x.1.wait_mask))).find(|t| t.2 != 0).map(|t| (t.0, t.1));
                if let Some((b, j)) = at {
                    dropped[b].insts[j].1.wait_mask = 0;
                    assert!(sched::verify_schedule(&dropped, isa).is_err(), "{}: a dropped scoreboard wait passes", k.name);
                }
                let mut short = s.clone();
                let pair = short.iter().enumerate().find_map(|(b, bl)| bl.insts.windows(2).position(|w| {
                    let (p, c) = (&w[0].0, &w[1].0);
                    !p.opc.is_var_latency() && w[0].1.stall >= 2 && p.reg_def().is_some_and(|(d, _)| c.reg_uses().iter().any(|&(u, _)| u == d))
                }).map(|j| (b, j)));
                if let Some((b, j)) = pair {
                    short[b].insts[j].1.stall = 1;
                    assert!(sched::verify_schedule(&short, isa).is_err(), "{}: a shortened fixed-latency stall passes", k.name);
                }
            }
        }
        assert!(stalls[1] < stalls[0], "{}: the dependency graph schedule ({}) is no shorter than the conservative one ({})", k.name, stalls[1], stalls[0]);
    }
}

#[test]
fn compile_determinism_bit_identical() {
    let a = all_kernels().unwrap();
    let b = all_kernels().unwrap();
    for (ka, kb) in a.iter().zip(&b) {
        let mut text = Vec::new();
        for mode in MODES {
            let opts = CompileOptions { sched_mode: mode, ..Default::default() };
            let (sa, sb) = (ka.sass(opts).unwrap(), kb.sass(opts).unwrap());
            assert_eq!(sa.words, sb.words, "{} {mode:?}: two compiles differ", ka.name);
            assert_eq!(sa.to_cubin().unwrap(), sb.to_cubin().unwrap(), "{} {mode:?}: two images differ", ka.name);
            assert_eq!(sa.to_qmd_desc().unwrap(), sb.to_qmd_desc().unwrap());
            // Scheduling preserves the non-padding instruction multiset.
            text.push(sa.words.iter().map(|w| (w.lo, w.hi & CTRL_FREE)).filter(|&(lo, _)| lo & 0xfff != 0x918).collect::<Vec<_>>());
        }
        for words in &mut text {
            words.sort_unstable();
        }
        assert_eq!(text[0], text[1], "{}: the modes' instructions differ", ka.name);
    }
}

#[test]
fn hmma_ldsm_quad_pair_alignment_and_reserved_top_regs() {
    for (src, name, kind) in [(GEMM, "gemm_coop_16x16x16", HmmaKind::F16), (BF16_KERNELS, "bf16_gemm_coop_16x16x16", HmmaKind::Bf16)] {
        let k = compile_splash(src, &[name]).unwrap().remove(0);
        for mode in MODES {
            let opts = CompileOptions { sched_mode: mode, ..Default::default() };
            let s = k.sass(opts).unwrap();
            let insts: Vec<_> = s.words.iter().enumerate().map(|(i, &w)| decode(w, (16 * i) as u32).unwrap().inst).collect();
            let mut mma = 0;
            let mut ldsm = [0; 2];
            for i in insts {
                match i.opc {
                    Opc::Hmma { kind: tag } => {
                        assert_eq!(tag, kind);
                        assert_eq!(i.d, i.c, "{name}: accumulator copied");
                        assert_eq!(i.d.unwrap() % 4, 0);
                        assert_eq!(i.a.unwrap() % 4, 0);
                        assert_eq!(i.b.reg().unwrap() % 2, 0);
                        mma += 1;
                    }
                    Opc::Ldsm { count: LdsmCount::X4, trans, .. } => {
                        ldsm[trans as usize] += 1;
                        assert_eq!(i.d.unwrap() % 4, 0);
                    }
                    _ => {}
                }
            }
            assert!(
                s.reg_count <= 128 && mma >= 2 && ldsm.iter().all(|&n| n > 0),
                "{name}: regs={}, HMMA={mma}, LDSM={ldsm:?}",
                s.reg_count
            );
            assert_eq!(s.code_bytes(), k.sass(opts).unwrap().code_bytes(), "{name} {mode:?}");
        }
    }
}

#[test]
fn llm_tensor_cores_compile_and_disassemble() {
    // Match the attention and MMQ fragments, including two adjacent accumulator atoms.
    for (input, accum, k, kind) in [
        ("f16", "f16", 16, HmmaKind::F16Acc),
        ("shader.i8", "i32", 32, HmmaKind::ImmaS8),
        ("shader.i8", "i32", 16, HmmaKind::ImmaS8K16),
        ("shader.f8e4m3", "f32", 32, HmmaKind::Qmma { a: Fp8::E4M3, b: Fp8::E4M3 }),
        ("shader.f8e5m2", "f32", 32, HmmaKind::Qmma { a: Fp8::E5M2, b: Fp8::E5M2 }),
    ] {
        let src = format!(r#"{{
            tile: {{
                workgroup_size: 32
                src: shader.buffer(u32)
                dst: shader.buffer_rw(u32)
                A: shader.coopmat({input}, 16, {k}, shader.matrix_a)
                B: shader.coopmat({input}, {k}, 16, shader.matrix_b)
                C: shader.coopmat({accum}, 16, 16, shader.matrix_accumulator)
                main: fn() {{
                    let a = coopmat_load(self.A, self.src[0], 16, 0)
                    let b = coopmat_load(self.B, self.src[128], 16, 1)
                    let c = coopmat_fill(self.C, 1)
                    let d = coopmat_mul_add(a, b, c)
                    coopmat_store(d, self.dst[0], 16, 0)
                }}
            }}
        }}"#);
        let kernel = compile_splash(&src, &["tile"]).unwrap().remove(0);
        let s = kernel.sass(Default::default()).unwrap();
        let mut count = 0;
        for (pc, &w) in s.words.iter().enumerate() {
            let ins = decode(w, 16 * pc as u32).unwrap();
            if ins.inst.opc != (Opc::Hmma { kind }) { continue; }
            let widths = ins.inst.opc.widths();
            assert_eq!(widths.d, if kind == HmmaKind::F16Acc { 2 } else { 4 });
            for (reg, width) in [(ins.inst.d, widths.d), (ins.inst.a, widths.a), (ins.inst.b.reg().copied(), widths.b), (ins.inst.c, widths.d)] {
                assert_eq!(reg.unwrap() % width, 0);
            }
            assert_eq!(sm120().encode_inst(&ins.inst, 0, &[]).unwrap().with_ctrl(ins.ctrl), w);
            let mut misaligned = ins.inst;
            misaligned.d = Some(1);
            assert!(sm120().encode_inst(&misaligned, 0, &[]).is_err());
            count += 1;
        }
        assert_eq!(count, 2);
    }
}

#[test]
fn fp4_packed_fragments_and_scale_liveness() {
    let src = r#"{ tile: {
        workgroup_size: 32
        src: shader.buffer(vec4u)
        sm: shader.workgroup(vec4u, 64)
        scales: shader.buffer(u32)
        dst: shader.buffer_rw(f32)
        A: shader.coopmat(shader.f4e2m1, 16, 64, shader.matrix_a)
        B: shader.coopmat(shader.f4e2m1, 64, 16, shader.matrix_b)
        C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
        main: fn() {
            let i = subgroup_lane()
            async_copy_16(self.sm[i], self.src[i], 16u)
            async_copy_16(self.sm[i+32u], self.src[i+32u], 16u)
            async_commit()
            async_wait(0u)
            barrier()
            let a = coopmat_load(self.A, self.sm[0], 2, shader.row_major)
            let b = coopmat_load(self.B, self.sm[32], 2, shader.column_major)
            var c = coopmat_fill(self.C, 0)
            c = coopmat_mul_add_scaled(a, b, c, self.scales[i], self.scales[i+32u], shader.FMT)
            coopmat_store(c, self.dst[0], 16, 0)
        }
    } }"#;
    for (name, fmt) in [("scale_ue4m3", BlockScale::Ue4M3), ("scale_ue8m0", BlockScale::Ue8M0)] {
        let k = compile_splash(&src.replace("FMT", name), &["tile"]).unwrap().remove(0);
        for mode in MODES {
            let s = k.sass(CompileOptions { sched_mode: mode, ..Default::default() }).unwrap();
            assert_eq!((s.static_shared_bytes, s.local_mem_bytes), (1024, 0));
            let (mut loads, mut swaps, mut products) = (0, 0, 0);
            for (pc, &w) in s.words.iter().enumerate() {
                let i = decode(w, 16 * pc as u32).unwrap().inst;
                match i.opc {
                    Opc::Ldsm { count: LdsmCount::X4, trans: false, .. } => loads += 1,
                    Opc::Shfl { mode: ShflMode::Bfly, lane: Some(1), clamp: 31 } => swaps += 1,
                    Opc::Hmma { kind } => {
                        assert_eq!(kind, HmmaKind::Omma(fmt));
                        let scales = i.scales.unwrap();
                        assert_eq!(scales.selector, ScaleSelector::Zero);
                        assert_ne!(scales.a, scales.b);
                        assert_eq!(sm120().encode_inst(&i, 0, &[]).unwrap().with_ctrl(w.ctrl()), w);
                        products += 1;
                    }
                    _ => {}
                }
            }
            assert_eq!((loads, swaps, products), (2, 1, 2));
        }
    }
    let unscaled = src.replace("_scaled(a, b, c, self.scales[i], self.scales[i+32u], shader.FMT)", "(a, b, c)");
    let k = compile_splash(&unscaled, &["tile"]).unwrap().remove(0);
    assert!(k.sass(Default::default()).unwrap_err().contains("unsupported MMA"));
}

#[test]
fn matrix_layouts_reject_unsafe_memory_accesses() {
    for (ty, usage, cols, base, stride, load, store, expected) in [
        ("f16", "a", 16, "src[0]", 32, 2, 0, "swizzle32"),
        ("f16", "a", 16, "sm[1]", 32, 2, 0, "swizzle32"),
        ("f16", "a", 16, "sm[0]", 33, 3, 0, "swizzle32"),
        ("f16", "accumulator", 16, "sm[0]", 32, 2, 0, "swizzle32"),
        ("shader.f8e4m3", "a", 32, "sm[0]", 32, 2, 0, "swizzle32"),
        ("shader.f4e2m1", "a", 64, "sm[0]", 32, 0, 1, "split a byte"),
    ] {
        let src = format!(r#"{{ tile: {{
            workgroup_size: 32
            src: shader.buffer(u8)
            sm: shader.workgroup(u8, 1024)
            dst: shader.buffer_rw(u8)
            T: shader.coopmat({ty}, 16, {cols}, shader.matrix_{usage})
            main: fn() {{
                let a = coopmat_load(self.T, self.{base}, {stride}, {load})
                coopmat_store(a, self.dst[0], 32, {store})
            }}
        }} }}"#);
        let k = compile_splash(&src, &["tile"]).unwrap().remove(0);
        let err = k.sass(Default::default()).unwrap_err();
        assert!(err.contains(expected), "{src}: {err}");
    }
}

#[test]
fn llm_mmq_quantized_prefill_compiles() {
    let source = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_mmq.splash");
    let names = ["mmq_q4k", "mmq_q5k", "mmq_iq4xs", "mmq_iq4nl", "mmq_q6k", "mmq_q3k"];
    for kernel in compile_splash(source, &names).unwrap() {
        let s = kernel.sass(CompileOptions { max_regs: 255, ..Default::default() }).unwrap();
        assert!(s.words.iter().any(|w| w.lo & 0xfff == 0x237), "{}", kernel.name);
        ElfView::parse(&s.to_cubin().unwrap()).unwrap();
        eprintln!("{} emitted {} bytes, {} regs", kernel.name, s.code_bytes_len, s.reg_count);
    }
}

#[test]
fn llm_fattn_mma_compiles() {
    let source = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_fattn_mma.splash");
    for kernel in compile_splash(source, &["fattn_mma_d128", "fattn_mma_d256"]).unwrap() {
        let s = kernel.sass(CompileOptions { max_regs: 255, ..Default::default() }).unwrap();
        assert!(s.words.iter().any(|w| w.lo & 0xfff == 0x23c && w.hi & 0x41800 == 0x0800));
        ElfView::parse(&s.to_cubin().unwrap()).unwrap();
        eprintln!("{} emitted {} bytes, {} regs", kernel.name, s.code_bytes_len, s.reg_count);
    }
}

#[test]
fn llm_stream_k_companion_kernels_compile() {
    let mmq = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_mmq.splash");
    let attn = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_fattn_mma.splash");
    for (source, names) in [
        (mmq, &["quantize_mmq_ds4", "quantize_mmq_d4", "mmq_fixup"][..]),
        (attn, &["fattn_mma_fixup_d128", "fattn_mma_fixup_d256"][..]),
    ] {
        for kernel in compile_splash(source, names).unwrap() {
            let s = kernel.sass(CompileOptions { max_regs: 255, ..Default::default() }).unwrap();
            ElfView::parse(&s.to_cubin().unwrap()).unwrap();
        }
    }
}

#[test]
fn matrix_lane_builtins_reject_out_of_bounds_constants() {
    for index in ["-1", "i32(-1)", "8u"] {
        for statement in [
            "self.dst[0] = f32(coopmat_row_of(self.C, IDX))",
            "self.dst[0] = f32(coopmat_col_of(self.C, IDX))",
            "self.dst[0] = coopmat_get(c, IDX)",
            "coopmat_store(coopmat_set(c, IDX, 1.0), self.dst[0], 16, 0)",
        ] {
            let src = format!(r#"{{
                tile: {{
                    workgroup_size: 32
                    dst: shader.buffer_rw(f32)
                    C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
                    main: fn() {{
                        let c = coopmat_fill(self.C, 0)
                        {}
                    }}
                }}
            }}"#, statement.replace("IDX", index));
            let kernel = compile_splash(&src, &["tile"]).unwrap().remove(0);
            let error = kernel.sass(Default::default()).unwrap_err();
            assert!(error.contains("matrix element index out of bounds"), "{statement} [{index}]: {error}");
        }
    }
}

#[test]
fn scalar_wide_ir_rejects_vector_operands() {
    use makepad_shader::shader_ir::*;
    use makepad_shader::shader_ir_compute::ComputeLayout;
    let mut m = IrModule::new();
    let v2u = m.vec_ty(2, IrScalar::U32);
    let mut f = IrFunction::new("main".into(), TY_VOID);
    let v = f.expr(ExprKind::Construct(vec![]), v2u);
    let w = f.expr(ExprKind::Lit(IrLit::U64(7)), TY_U64);
    let bad = [
        (f.expr(ExprKind::Convert(v), TY_U64), "wide conversion requires equal lane counts"),
        (f.expr(ExprKind::Convert(w), v2u), "wide conversion requires equal lane counts"),
        (f.expr(ExprKind::Binary(BinOp::Add, w, v), TY_U64), "expected scalar u64 operands"),
        (f.expr(ExprKind::Binary(BinOp::Shr, w, v), TY_U64), "wide shift requires a scalar integer count"),
    ];
    m.functions.push(f);
    for (id, message) in bad {
        m.functions[0].body = vec![Stmt::Expr(id)];
        let err = makepad_os_nv_sass::lower::lower(&m, 0, &ComputeLayout::default(), sm120()).unwrap_err();
        assert_eq!(err, message);
    }
}

#[test]
fn llm_stream_k_wide_arithmetic_matches_cpu() {
    use makepad_os_nv::{NvConfig, NvDevice, SimNvTransport};
    let src = r#"{
        wide: {
            workgroup_size: 1
            x: shader.buffer(u64)
            dst: shader.buffer_rw(u64)
            main: fn() {
                let t = u64(group_id().x)
                let a = self.x[t * u64(2)]
                let b = self.x[t * u64(2) + u64(1)]
                let p = t * u64(10)
                self.dst[p] = a + b
                self.dst[p + u64(1)] = a - b
                self.dst[p + u64(2)] = a * b
                self.dst[p + u64(3)] = a / b
                self.dst[p + u64(4)] = a % b
                var lt = 0u
                if a < b { lt = 1u }
                self.dst[p + u64(5)] = u64(lt)
                self.dst[p + u64(6)] = a >> b
                self.dst[p + u64(7)] = a << b
                self.dst[p + u64(8)] = u64(i64(a))
                self.dst[p + u64(9)] = u64(i64(i32(a)))
            }
        }
    }"#;
    let kernel = compile_splash(src, &["wide"]).unwrap().remove(0).sass(Default::default()).unwrap();
    let cases: &[(u64, u64)] = &[
        (u64::MAX - 1, 0), (u64::MAX, 1 << 32), (1 << 32, (1 << 32) + 1), (0x1234_5678_fedc_ba98, 17),
        (0x1234_5678_fedc_ba98, 32), (u64::MAX, 63), (u64::MAX, 64),
    ];
    let input: Vec<_> = cases.iter().flat_map(|&(a, b)| a.to_le_bytes().into_iter().chain(b.to_le_bytes())).collect();
    let tx = SimNvTransport::default();
    let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
    let x = dev.alloc_vram(input.len() as u64, 256).unwrap();
    dev.dma_h2d(x, &input).unwrap();
    let mut out = vec![0; cases.len() * 10 * 8];
    let dst = dev.alloc_vram(out.len() as u64, 256).unwrap();
    let params = pack_params(&kernel.layout, &[("x", x.0), ("dst", dst.0)]);
    let program = dev.upload_sass(&kernel).unwrap();
    let fence = dev.launch_kernel(&program, [cases.len() as u32, 1, 1], &params).unwrap();
    dev.wait_fence(fence, 1000).unwrap();
    dev.dma_d2h(&mut out, dst).unwrap();
    for (&(a, b), bytes) in cases.iter().zip(out.chunks_exact(80)) {
        let actual: Vec<_> = bytes.chunks_exact(8).map(|w| u64::from_le_bytes(w.try_into().unwrap())).collect();
        assert_eq!(actual, [a.wrapping_add(b), a.wrapping_sub(b), a.wrapping_mul(b), a / b.max(1), a % b.max(1),
            u64::from(a < b), a.checked_shr(b as u32).unwrap_or(0), a.checked_shl(b as u32).unwrap_or(0), a, a as i32 as i64 as u64]);
    }
    dev.free_kernel(program).unwrap();
    dev.free_vram(dst).unwrap();
    dev.free_vram(x).unwrap();
    dev.shutdown().unwrap();
}

#[test]
fn llm_splash_gemm_prefill_compiles() {
    let source = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_gemm.splash");
    for (name, expected) in [("llm_gemm_f16", Some(HmmaKind::F16)), ("llm_gemm_bf16", Some(HmmaKind::Bf16)), ("llm_gemm_f32", None)] {
        let kernel = compile_splash(source, &[name]).unwrap().remove(0);
        let s = kernel.sass(Default::default()).unwrap();
        let mut tile = None;
        for (pc, &w) in s.words.iter().enumerate() {
            if let Opc::Hmma { kind } = decode(w, 16 * pc as u32).unwrap().inst.opc { tile = Some(kind); }
        }
        assert_eq!(tile, expected, "{name}");
        ElfView::parse(&s.to_cubin().unwrap()).unwrap();
    }
}

#[test]
fn iter_counter_mutable_konst_regression_p1_1() {
    use makepad_shader::shader_ir::*;
    use makepad_shader::shader_ir_compute::{compute_target_layout, ComputeTarget};
    let mut m = IrModule::new();
    m.workgroup = [1, 1, 1];
    let counter = m.global(IrGlobalKind::IterCounter, LiveId::from_str("_mp_iter"), TY_U32);
    let arr = m.ty(IrTy::Array(TY_U32, 0));
    let out = m.global(IrGlobalKind::Io(IrIo::Storage(true)), LiveId::from_str("out"), arr);
    let mut f = IrFunction::new("main".into(), TY_VOID);
    let c = f.expr(ExprKind::Global(counter), TY_U32);
    let z = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
    let v = f.expr(ExprKind::Lit(IrLit::U32(19)), TY_U32);
    let sum = f.expr(ExprKind::Binary(BinOp::Add, v, c), TY_U32);
    let buf = f.expr(ExprKind::Global(out), arr);
    let dst = f.expr(ExprKind::Index(buf, z), TY_U32);
    f.body = vec![Stmt::Assign(c, v), Stmt::Assign(dst, sum)];
    m.functions.push(f);
    let layout = compute_target_layout(&m, ComputeTarget::Ptx).unwrap();
    let f = cf_reconv::flatten(lower_ir(&m, 0, &layout, SassArch::Sm120).unwrap()).unwrap();
    let add = f.blocks.iter().flat_map(|b| &b.insts).find(|i| matches!(i.opc, Opc::IAdd { .. })).unwrap();
    assert!(matches!(add.b, Src::Reg(_)), "mutable counter folded as {:?}", add.b);
}

#[test]
fn scoreboard_no_active_reuse_and_list_sched_cycle_reduction() {
    let mut code = Vec::new();
    for j in 0..8 {
        let mut i = Inst::new(Opc::Ldg { width: MemWidth::B128, offset: i32::from(j) * 16 });
        i.a = Some(0);
        i.d = Some(4 + j * 4);
        code.push(i);
        let mut mov = Inst::new(Opc::Mov);
        mov.d = Some(64 + j);
        mov.b = Src::Reg(4 + j * 4);
        code.push(mov);
    }
    let blocks = [Block { insts: code }];
    let mut dep = sched::schedule(&blocks, sm120(), SchedMode::DependencyGraph).unwrap();
    let reference = sched::schedule(&blocks, sm120(), SchedMode::Conservative).unwrap();
    sched::verify_schedule(&dep, sm120()).unwrap();
    assert!(matches!(dep[0].insts[1].0.opc, Opc::Ldg { .. }), "independent load should precede dependent move");
    let cycles = |s: &sched::Scheduled| s.iter().flat_map(|b| &b.insts).map(|(_, c)| u32::from(c.stall)).sum::<u32>();
    assert!(cycles(&dep) * 4 <= cycles(&reference) * 3);
    dep[0].insts[1].1.wr_bar = dep[0].insts[0].1.wr_bar;
    assert!(sched::verify_schedule(&dep, sm120()).is_err(), "reused open write scoreboard");
    let mut bad = reference.clone();
    bad[0].insts[0].1.rd_bar = bad[0].insts[0].1.wr_bar;
    assert!(sched::verify_schedule(&bad, sm120()).is_err(), "read and write scoreboards alias");
    let mut h = Inst::new(Opc::Hmma { kind: HmmaKind::F16 });
    h.d = Some(0);
    h.a = Some(4);
    h.b = Src::Reg(8);
    h.c = Some(0);
    for mode in MODES {
        let code = sched::schedule(&[Block { insts: vec![h] }], sm120(), mode).unwrap();
        assert!(code[0].insts.len() >= 2 && cycles(&code) >= 30);
        sched::verify_schedule(&code, sm120()).unwrap();
    }
}

#[test]
fn shared_store_widening_respects_alignment_and_observations() {
    let stores = |stride, first_offset, barrier| {
        let mut build = Mb::new();
        let (lane, read_lane) = build.def(Opc::S2R(SpecialReg::TidX), None, Src::Zero, None);
        let (base, address) = build.def(Opc::IMad { signed: false }, Some(lane), Src::Imm(stride), None);
        build.m.body.extend([read_lane, address]);
        for k in 0..8 {
            if barrier && k == 4 {
                build.m.body.push(MNode::Inst(MInst::new(Opc::BarSync)));
            }
            let op = Opc::Sts { width: MemWidth::U16, offset: first_offset + 2 * k };
            let store = build.inst(op, None, Some(base), Src::Reg(lane), None);
            build.m.body.push(store);
        }
        let mut f = cf_reconv::flatten(build.m).unwrap();
        makepad_os_nv_sass::opt::coalesce_shared_stores(&mut f, true);
        f.blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|i| match i.opc {
                Opc::Sts { width, offset } => Some((width, offset)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(stores(16, 0, false), [(MemWidth::B128, 0)]);
    assert_eq!(stores(8, 0, false), [(MemWidth::B64, 0), (MemWidth::B64, 8)]);
    assert_eq!(stores(16, 0, true), [(MemWidth::B64, 0), (MemWidth::B64, 8)]);
    assert_eq!(stores(2, 0, false), (0..8).map(|k| (MemWidth::U16, 2 * k)).collect::<Vec<_>>());
    assert_eq!(stores(16, 2, false), [(MemWidth::U16, 2), (MemWidth::B32, 4), (MemWidth::B64, 8), (MemWidth::U16, 16)]);
}

#[test]
fn s3e_kernel_resource_limits() {
    let mut failures = Vec::new();
    for k in s3c_kernels().unwrap() {
        let (regs, words) = match k.name.as_str() {
            "gemm_coop_16x16x16" => (64, 520),
            "rope_multi" => (40, 240),
            "gemv_q80" => (40, usize::MAX),
            "bf16_gemm_coop_16x16x16" => (32, usize::MAX),
            _ => continue,
        };
        let s = k.sass(CompileOptions { sched_mode: SchedMode::DependencyGraph, ..Default::default() }).unwrap();
        if s.reg_count > regs || s.words.len() > words {
            failures.push(format!("{}: {} registers (limit {regs}), {} words", k.name, s.reg_count, s.words.len()));
        }
        if k.name == "gemm_coop_16x16x16" {
            let code: Vec<_> = s.words.iter().enumerate().map(|(pc, &w)| decode(w, 16 * pc as u32).unwrap().inst.opc).collect();
            for w in [MemWidth::B64, MemWidth::B128] {
                assert!(code.iter().any(|op| matches!(op,Opc::Sts { width,.. } if *width==w)), "missing STS {w:?}");
            }
            assert!(!code.iter().any(|op| matches!(op, Opc::Sts { width: MemWidth::U16, .. })));
            let h = code.iter().position(|op| matches!(op, Opc::Hmma { .. })).unwrap();
            let (last, first) = code
                .iter()
                .enumerate()
                .skip(h)
                .find_map(|(pc, op)| match *op {
                    Opc::Bra { target } if (target as usize / 16) <= h => Some((pc, target as usize / 16)),
                    _ => None,
                })
                .expect("tensor core K loop");
            assert!(
                !code[first..last].iter().any(|op| matches!(op, Opc::Bssy { .. } | Opc::Bsync { .. })),
                "reconvergence inside the K loop"
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn compile_determinism_bit_identical_coopmat_and_q80() {
    for k in s3c_kernels().unwrap() {
        let mut cycles = Vec::new();
        for sched_mode in MODES {
            let opts = CompileOptions { sched_mode, ..Default::default() };
            let s = k.sass(opts).unwrap();
            if sched_mode == SchedMode::DependencyGraph {
                let half_stores =
                    s.words.iter().filter(|&&w| matches!(decode(w, 0).unwrap().inst.opc, Opc::Sts { width: MemWidth::U16, .. })).count();
                eprintln!("{}: regs={} words={} STS.U16={half_stores}", k.name, s.reg_count, s.words.len());
            }
            assert_eq!(s.code_bytes(), k.sass(opts).unwrap().code_bytes(), "{} {sched_mode:?}", k.name);
            cycles.push(s.words.iter().map(|w| u32::from(w.ctrl().stall)).sum::<u32>());
            if k.name == "gemv_q80" {
                assert!(
                    s.words.iter().enumerate().any(|(i, &w)| {
                        let i = decode(w, 16 * i as u32).unwrap().inst;
                        matches!(i.opc, Opc::Idp4a { .. }) && i.c.is_some()
                    }),
                    "gemv_q80 must contain a fused dp4a"
                );
            }
        }
        if matches!(k.name.as_str(), "gemv_q80" | "gemm_coop_16x16x16") {
            assert!(cycles[1] * 4 <= cycles[0] * 3, "{}: {cycles:?}", k.name);
        }
    }
}

#[test]
fn store_read_hazard_across_loop_backedge() {
    let mut init = Inst::new(Opc::Mov);
    init.d = Some(6);
    init.b = Src::Zero;
    let mut address = Inst::new(Opc::Ldc { wide: true, offset: sm120().param_cbank_offset() });
    address.d = Some(2);
    let mut value = Inst::new(Opc::Mov);
    value.d = Some(4);
    value.b = Src::Reg(6);
    let mut advance = Inst::new(Opc::IAdd { wide: false, neg_a: false, neg_b: false });
    advance.d = Some(6);
    advance.a = Some(6);
    advance.b = Src::Imm(1);
    let mut again = Inst::new(Opc::ISetp { cmp: ICmp::Lt, signed: false, logic: PredLogic::And });
    again.a = Some(6);
    again.b = Src::Imm(32);
    again.pd = Some(0);
    let mut store = Inst::new(Opc::Stg { width: MemWidth::B32, offset: 0 });
    store.a = Some(2);
    store.b = Src::Reg(4);
    let mut back = Inst::new(Opc::Bra { target: 1 });
    back.guard = Some((0, false));
    let blocks = [
        Block { insts: vec![Inst::new(Opc::LdcuDesc { offset: sm120().mem_desc_cbank_offset() }), init] },
        Block { insts: vec![address, value, advance, again, store, back] },
        Block { insts: vec![Inst::new(Opc::Exit)] },
    ];
    // R2:R3 and R4 are defined only in block 1, before the store on every visit.
    assert_eq!(successors(&blocks, 1), [1, 2]);
    let mut schedule = sched::schedule(&blocks, sm120(), SchedMode::DependencyGraph).unwrap();
    sched::verify_schedule(&schedule, sm120()).unwrap();
    let (_, ctrl) = schedule[1].insts.iter_mut().find(|(i, _)| i.opc == store.opc).unwrap();
    assert_ne!(ctrl.rd_bar, SB_NONE, "the loop redefines the store source");
    ctrl.rd_bar = SB_NONE;
    assert!(sched::verify_schedule(&schedule, sm120()).is_err());
}

#[test]
fn test_p1_sched_alloc_reuses_already_waited_sb_and_pred_waw() {
    // All write slots are occupied. The LDC overwrites R3 and can reuse its slot.
    let mut insts = Vec::new();
    for r in 0..6 {
        let mut read = Inst::new(Opc::S2R(SpecialReg::TidX));
        read.d = Some(r);
        insts.push(read);
    }
    insts.push(Inst::new(Opc::Bssy { bar: 0, target: 1 }));
    let mut consume = Inst::new(Opc::Ldc { wide: false, offset: 0x380 });
    consume.d = Some(3);
    insts.push(consume);
    let s = sched::schedule(&[Block { insts }], sm120(), SchedMode::DependencyGraph).unwrap();
    let code = &s[0].insts;
    let input = code.iter().find(|(i, _)| i.d == Some(3)).unwrap().1.wr_bar;
    let consumer = code.iter().find(|(i, _)| i.opc == consume.opc).unwrap().1;
    assert_eq!(consumer.wr_bar, input);
    assert_eq!(consumer.wait_mask, 1 << input);

    let mut fp = Inst::new(Opc::FSetp { cmp: FCmp::Eq, logic: PredLogic::And, abs_a: false });
    let mut int = Inst::new(Opc::ISetp { cmp: ICmp::Eq, signed: false, logic: PredLogic::And });
    fp.pd = Some(0);
    int.pd = Some(0);
    let mut s = sched::schedule(&[Block { insts: vec![fp, int] }], sm120(), SchedMode::DependencyGraph).unwrap();
    sched::verify_schedule(&s, sm120()).unwrap();
    assert!(s[0].insts[0].1.stall >= sm120().pred_sel_latency());
    s[0].insts[0].1.stall = sm120().pred_sel_latency() - 1;
    assert!(sched::verify_schedule(&s, sm120()).is_err());
}

#[test]
fn test_s3e_production_splash_kernels_compile_and_verify() {
    let mut kernels = compile_splash(LLM, &["gemv_q4k", "gemv_q6k", "gated_delta_net_v4", "attn_decode"]).unwrap();
    kernels.extend(compile_splash(ATTENTION_D64, &["attention_d64"]).unwrap());
    let mut failures = Vec::new();
    for k in kernels {
        for sched_mode in MODES {
            let opts = CompileOptions { sched_mode, emit_debug_text: true, ..Default::default() };
            match k.sass(opts) {
                Ok(s) => {
                    let cubin = s.to_cubin().unwrap();
                    ElfView::parse(&cubin).unwrap();
                    for (pc, &word) in s.words.iter().enumerate() {
                        decode(word, 16 * pc as u32).unwrap();
                    }
                    if k.name == "attention_d64" {
                        eprintln!("attention_d64: {sched_mode:?} regs={} words={}", s.reg_count, s.words.len());
                        assert_eq!(s.static_shared_bytes.max(s.dynamic_shared_bytes), 32768);
                        assert!(s.reg_count <= 104, "attention_d64 uses {} registers", s.reg_count);
                    }
                }
                Err(e) => failures.push(format!("{} {sched_mode:?}: {e}", k.name)),
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn two_block_store_read_hazard() {
    let mut update = Inst::new(Opc::IAdd { wide: false, neg_a: false, neg_b: false });
    update.a = Some(4);
    update.d = Some(4);
    update.b = Src::Imm(1);
    let mut store = Inst::new(Opc::Sts { width: MemWidth::B32, offset: 0 });
    store.b = Src::Reg(4);
    let blocks = [Block { insts: vec![update] }, Block { insts: vec![store, Inst::new(Opc::Bra { target: 0 })] }];
    let mut s = sched::schedule(&blocks, sm120(), SchedMode::DependencyGraph).unwrap();
    sched::verify_schedule(&s, sm120()).unwrap();
    let ctrl = &mut s[1].insts[0].1;
    assert_eq!(ctrl.rd_bar, 5);
    ctrl.rd_bar = SB_NONE;
    assert!(sched::verify_schedule(&s, sm120()).is_err());
}

#[test]
fn guarded_epilogue_elides_store_read_barrier() {
    let mut addr = Inst::new(Opc::Ldc { wide: true, offset: 0x380 });
    addr.d = Some(2);
    let mut data = Inst::new(Opc::Mov);
    data.d = Some(4);
    let mut store = Inst::new(Opc::Stg { width: MemWidth::B32, offset: 0 });
    store.a = Some(2);
    store.b = Src::Reg(4);
    let mut skip = Inst::new(Opc::Bra { target: 2 });
    skip.guard = Some((0, true));
    let blocks = [
        Block { insts: vec![addr, data, skip] },
        Block { insts: vec![store] },
        Block { insts: vec![Inst::new(Opc::Bsync { bar: 0 }), Inst::new(Opc::Exit)] },
    ];
    let s = sched::schedule(&blocks, sm120(), SchedMode::DependencyGraph).unwrap();
    assert_eq!(s[1].insts[0].1.rd_bar, SB_NONE);
    sched::verify_schedule(&s, sm120()).unwrap();
}

#[test]
fn test_s3e_sink_ldc_outer_loop_over_inner_loop() {
    let v = |v| VRef { v, c: 0 };
    let load = |dst, offset| MInst { d: Some(v(dst)), ..MInst::new(Opc::Ldc { wide: false, offset }) };
    let use_word = |src| MInst { a: Some(v(3)), b: Src::Reg(v(src)), ..MInst::new(Opc::Sts { width: MemWidth::B32, offset: 0 }) };
    let branch = |target, pred| MInst { guard: Some((pred, false)), ..MInst::new(Opc::Bra { target }) };
    // Headers 1 and 2 start the outer and inner loops. Value 2 spans both sides of the inner loop.
    let mut f = FlatFunc {
        blocks: vec![
            Block { insts: vec![load(0, 0), load(1, 4), load(2, 8)] },
            Block { insts: vec![use_word(2)] },
            Block { insts: vec![use_word(1)] },
            Block { insts: vec![branch(2, 0)] },
            Block { insts: vec![use_word(0), use_word(2), branch(1, 1)] },
            Block { insts: vec![MInst::new(Opc::Exit)] },
        ],
        vsize: vec![1; 4],
        npred: 2,
        shared_bytes: 0,
        uses_bar: false,
        conv_barriers: 0,
    };
    makepad_os_nv_sass::opt::sink_ldc(&mut f);
    assert_eq!(f.blocks[4].insts[0], load(0, 0));
    assert_eq!(f.blocks[0].insts, [load(1, 4), load(2, 8)]);
    let inner_end = f.blocks[..4].iter().map(|b| b.insts.len() as u32).sum::<u32>();
    assert_eq!(regalloc::intervals(&f)[0].unwrap().0, inner_end);
}

#[test]
fn test_s3e_reduce_pressure_preserves_guarded_ldg_and_pred_limit() {
    let mut builder = Mb::new();
    let mut code = vec![builder.inst(Opc::LdcuDesc { offset: 0x358 }, None, None, Src::Zero, None)];
    let (global, load_pointer) = builder.def(Opc::Ldc { offset: 0x380, wide: true }, None, Src::Zero, None);
    let (lane, read_lane) = builder.def(Opc::S2R(SpecialReg::TidX), None, Src::Zero, None);
    code.extend([load_pointer, read_lane]);
    let data: Vec<_> = (0..12).map(|_| builder.v(4)).collect();
    for &d in &data {
        for c in 0..4 {
            code.push(builder.inst(Opc::Mov, Some(VRef { c, ..d }), None, Src::Zero, None));
        }
    }
    for (k, &d) in data.iter().enumerate() {
        let p = builder.m.pred();
        let mut cmp = MInst::new(Opc::ISetp { cmp: ICmp::Lt, signed: false, logic: PredLogic::And });
        cmp.a = Some(lane);
        cmp.b = Src::Imm((k + 1) as u32);
        cmp.pd = Some(p);
        code.push(MNode::Inst(cmp));
        let mut load = MInst::new(Opc::Ldg { width: MemWidth::B128, offset: (k * 16) as i32 });
        load.d = Some(d);
        load.a = Some(global);
        load.guard = Some((p, false));
        code.push(MNode::Inst(load));
    }
    for (k, &d) in data.iter().enumerate() {
        code.push(builder.inst(Opc::Sts { width: MemWidth::B128, offset: (16 * k) as i32 }, None, Some(lane), Src::Reg(d), None));
    }
    builder.m.body = code;
    let mut flat = cf_reconv::flatten(builder.m).unwrap();
    let before = regalloc::allocate(&flat, 128, 8, 2).unwrap().1.reg_count;
    makepad_os_nv_sass::opt::reduce_pressure(&mut flat, 8, 2);
    cf_reconv::verify_reconvergence(&flat.blocks).unwrap();
    let insts = &flat.blocks[0].insts;
    for &d in &data {
        let load = insts.iter().position(|i| i.d == Some(d) && matches!(i.opc, Opc::Ldg { .. })).unwrap();
        for c in 0..4 {
            assert!(insts[..load].iter().any(|i| i.d == Some(VRef { c, ..d }) && i.opc == Opc::Mov && i.guard.is_none()));
        }
    }
    let (phys, alloc) = regalloc::allocate(&flat, 128, 8, 2).unwrap();
    assert!(alloc.reg_count < before, "the pass must actually reorder the slice");
    regalloc::verify_regalloc(&flat, &phys, &alloc, 2).unwrap();
    for mode in MODES {
        sched::verify_schedule(&sched::schedule(&phys.blocks, sm120(), mode).unwrap(), sm120()).unwrap();
    }
}

#[test]
fn test_s3e_bf16_non_precise_elides_quiet_fixup_and_precise_keeps_it() {
    let k = compile_splash(BF16_KERNELS, &["bf16_gemm_coop_16x16x16"]).unwrap().remove(0);
    let s = k.sass(Default::default()).unwrap();
    let ops: Vec<_> = s.words.iter().map(|&w| decode(w, 0).unwrap().inst.opc).collect();
    assert!(s.reg_count <= 32);
    assert!(!ops.iter().any(|op| matches!(op, Opc::FSetp { .. })));
    assert!(ops.iter().filter(|op| matches!(op, Opc::F2Fp { kind: F16PackKind::Bf16x2 })).count() >= 16);

    let src = r#"{ convert_bf: {
        workgroup_size: 32
        precise_math: true
        x: shader.buffer(f32)
        dst: shader.buffer_rw(bf16)
        main: fn() { let i = local_id().x; self.dst[i] = bf16(self.x[i]) }
    } }"#;
    let k = compile_splash(src, &["convert_bf"]).unwrap().remove(0);
    let s = k.sass(Default::default()).unwrap();
    let ops: Vec<_> = s.words.iter().map(|&w| decode(w, 0).unwrap().inst.opc).collect();
    assert!(ops.iter().any(|op| matches!(op, Opc::FSetp { cmp: FCmp::Nan, .. })));
    assert!(ops.contains(&Opc::Sel));
}

/// Inspect the innermost emitted loop containing the representative arithmetic
/// instruction. A wait retires old loads before this instruction sets its barrier.
fn loop_load_overlap(s: &CompiledSass, arithmetic: impl Fn(Opc) -> bool) -> (u32, u32) {
    let code: Vec<_> = s.words.iter().enumerate().map(|(pc, &w)| decode(w, 16 * pc as u32).unwrap()).collect();
    let anchor = code.iter().position(|d| arithmetic(d.inst.opc)).expect("loop arithmetic");
    let (begin, end) = code.iter().enumerate().skip(anchor).filter_map(|(end, d)| {
        let Opc::Bra { target } = d.inst.opc else { return None };
        let begin = target as usize / 16;
        (begin <= anchor && begin < end).then_some((begin, end))
    }).min_by_key(|&(begin, end)| end - begin).expect("loop back edge");
    let mut pending = 0u8;
    let mut peak = 0;
    let mut guards = 0u8;
    for d in &code[begin..=end] {
        pending &= !d.ctrl.wait_mask;
        if matches!(d.inst.opc, Opc::Ldg { .. }) {
            assert_ne!(d.ctrl.wr_bar, SB_NONE);
            pending |= 1 << d.ctrl.wr_bar;
            peak = peak.max(pending.count_ones());
            if let Some((p, _)) = d.inst.guard {
                guards |= 1 << p;
            }
        }
    }
    (peak, guards.count_ones())
}

#[test]
fn test_s3e_bf16_gemm_overlaps_ldgs_and_rotates_predicates() {
    let k = compile_splash(BF16_KERNELS, &["bf16_gemm_coop_16x16x16"]).unwrap().remove(0);
    let s = k.sass(Default::default()).unwrap();
    let (loads, guards) = loop_load_overlap(&s, |op| matches!(op, Opc::Hmma { .. }));
    assert!(loads >= 2, "{loads} overlapping BF16 loads");
    assert!(guards >= 2, "{guards} distinct load predicates");
    assert!(s.reg_count <= 32);
}

#[test]
fn test_s3e_gemv_q80_overlaps_weight_loads_within_40_regs() {
    let k = compile_splash(LLM, &["gemv_q80"]).unwrap().remove(0);
    let s = k.sass(Default::default()).unwrap();
    assert!(s.reg_count <= 40);
    let (loads, _) = loop_load_overlap(&s, |op| matches!(op, Opc::Idp4a { .. }));
    assert_eq!(loads, 5, "weight-load overlap in the GEMV inner loop");
    let swaps: Vec<_> = s.words.iter().enumerate().filter_map(|(pc, &w)| match decode(w, 16 * pc as u32).unwrap().inst.opc {
        Opc::Shfl { mode: ShflMode::Bfly, lane, .. } => Some(lane),
        _ => None,
    }).collect();
    assert_eq!(swaps, [16, 8, 4, 2, 1].map(Some));
}

#[test]
fn test_s3e_cse_dedups_single_def_imm_not_guarded_ldg_zero_init() {
    let mut b = Mb::new();
    let (lane, read_lane) = b.def(Opc::S2R(SpecialReg::TidX), None, Src::Zero, None);
    let (addr, pointer) = b.def(Opc::Ldc { wide: true, offset: 0x380 }, None, Src::Zero, None);
    let mut body = vec![read_lane, pointer];
    let load_dests = [b.v(1), b.v(1)];
    for (k, &q) in load_dests.iter().enumerate() {
        let (literal, init) = b.def(Opc::Mov, None, Src::Imm(0), None);
        let (product, multiply) = b.def(Opc::IMad { signed: false }, Some(lane), Src::Imm(3), Some(literal));
        body.extend([init, multiply]);
        let offset = k as i32 * 8;
        body.push(b.inst(Opc::Sts { width: MemWidth::B32, offset }, None, Some(lane), Src::Reg(product), None));

        let p = b.m.pred();
        let mut cmp = MInst::new(Opc::ISetp { cmp: ICmp::Lt, signed: false, logic: PredLogic::And });
        (cmp.a, cmp.b, cmp.pd) = (Some(lane), Src::Imm(k as u32 + 1), Some(p));
        body.push(MNode::Inst(cmp));
        body.push(b.inst(Opc::Mov, Some(q), None, Src::Imm(0), None));
        let mut load = MInst::new(Opc::Ldg { width: MemWidth::B32, offset });
        (load.a, load.d, load.guard) = (Some(addr), Some(q), Some((p, false)));
        body.push(MNode::Inst(load));
        body.push(b.inst(Opc::Sts { width: MemWidth::B32, offset: offset + 4 }, None, Some(lane), Src::Reg(q), None));
    }
    b.m.body = body;
    let flat = regalloc::dce(makepad_os_nv_sass::opt::optimize(cf_reconv::flatten(b.m).unwrap()));
    let code = &flat.blocks[0].insts;
    let products: Vec<_> = code.iter().filter(|i| matches!(i.opc, Opc::IMad { .. })).collect();
    assert_eq!(products.len(), 1, "identical register-only addends must allow IMAD reuse");
    let constant = products[0].c.expect("register-only literal addend");
    let zero = |i: &MInst| i.opc == Opc::Mov && i.guard.is_none() && matches!(i.b, Src::Imm(0) | Src::Zero);
    assert_eq!(code.iter().filter(|i| zero(i) && !load_dests.contains(&i.d.unwrap())).count(), 1);
    assert!(code.iter().any(|i| zero(i) && i.d == Some(constant)));
    for q in load_dests {
        let at = code.iter().position(|i| i.d == Some(q) && i.guard.is_some() && matches!(i.opc, Opc::Ldg { .. })).unwrap();
        assert!(code[..at].iter().any(|i| i.d == Some(q) && zero(i)), "guarded load lost its immediate fallback");
    }
}

#[test]
fn test_s3e_async_and_barrier_sync_stalls_and_verifier() {
    let isa = sm120();
    let mut copy = PhysInst::new(Opc::Ldgsts { width: MemWidth::B64, bypass: false, mode: LdgstsMode::ZFill, sm_off: 0x400, gm_off: 4 });
    copy.a = Some(10);
    copy.b = Src::Reg(8);
    let commit = PhysInst::new(Opc::Ldgdepbar);
    let wait = |count| PhysInst::new(Opc::Depbar { bar: 0, count });
    let bar = PhysInst::new(Opc::BarSync);
    let mut addr = PhysInst::new(Opc::IMadWide { signed: false });
    (addr.d, addr.a, addr.b, addr.c) = (Some(12), Some(0), Src::Imm(8), Some(6));
    let mut load = PhysInst::new(Opc::Lds { width: MemWidth::B64, offset: 0x400 });
    (load.d, load.a) = (Some(2), Some(8));
    let mut store = PhysInst::new(Opc::Stg { width: MemWidth::B64, offset: 0 });
    (store.a, store.b) = (Some(12), Src::Reg(2));
    let exit = PhysInst::new(Opc::Exit);
    let chain = [Block { insts: vec![copy, commit, wait(1), commit, wait(0), bar, addr, load, store, exit] }];
    for mode in MODES {
        let s = sched::schedule(&chain, isa, mode).unwrap();
        sched::verify_schedule(&s, isa).unwrap();
        if mode == SchedMode::DependencyGraph {
            let code = &s[0].insts;
            let position = |inst| code.iter().position(|(i, _)| *i == inst).unwrap();
            assert_eq!(code[position(bar) + 1].0, load);
            for (inst, minimum, error) in [
                (copy, 4, "cycles after LDGSTS"),
                (wait(1), 4, "cycles after DEPBAR"),
                (wait(0), 4, "cycles after DEPBAR"),
                (bar, 6, "cycles after barrier"),
            ] {
                let k = position(inst);
                assert!(code[k].1.stall >= minimum);
                let mut short = s.clone();
                short[0].insts[k].1.stall = 1;
                assert!(sched::verify_schedule(&short, isa).unwrap_err().contains(error));
                if matches!(inst.opc, Opc::Depbar { .. }) {
                    assert!(!code[k].1.yield_hint);
                    let mut yielding = s.clone();
                    yielding[0].insts[k].1.yield_hint = true;
                    assert!(sched::verify_schedule(&yielding, isa).unwrap_err().contains("yield_hint"));
                }
            }
        }
    }

    // Reading the old R2 before LDS overwrites it keeps the ALU instruction
    // first without adding a result-latency dependency to the shared load.
    let mut add = PhysInst::new(Opc::IAdd { wide: false, neg_a: false, neg_b: false });
    (add.d, add.a, add.b) = (Some(4), Some(2), Src::Imm(1));
    let mut s = sched::schedule(&[Block { insts: vec![bar, add, load, exit] }], isa, SchedMode::DependencyGraph).unwrap();
    sched::verify_schedule(&s, isa).unwrap();
    assert_eq!([0, 1].map(|k| (s[0].insts[k].0, s[0].insts[k].1.stall)), [(bar, 1), (add, 5)]);
    assert_eq!(s[0].insts[2].0, load);
    s[0].insts[1].1.stall = 4;
    assert!(sched::verify_schedule(&s, isa).unwrap_err().contains("cycles after barrier"));
}
