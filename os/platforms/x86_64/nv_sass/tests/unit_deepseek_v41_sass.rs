//! CPU-only SM120 gate for the quantized pairs and their Splash callers.
mod common;
#[path = "../../../../../platform/script/tests/support/ml_programs.rs"]
pub mod ml_programs;

use common::{compile_splash, SplashKernel};
use makepad_os_nv_sass::cubin::{eiattr, parse_nv_info, ElfView};
use makepad_os_nv_sass::isa::disasm::decode;
use makepad_os_nv_sass::isa::{ICmp, MemWidth, MufuFn, PredLogic, ShfKind, SpecialReg};
use makepad_os_nv_sass::{Cbuf0Writer, CompileOptions, CompiledSass, Opc, PhysInst, SassArch, SchedMode, Src};
use makepad_script::LiveId;

const MHC: &str = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_mhc.splash");
const MOE: &str = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_moe.splash");
const CORE: &str = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_core.splash");
const MMVQ: &str = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_mmvq.splash");
const CSA2: &str = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_csa2.splash");
const MODES: [SchedMode; 2] = [SchedMode::Conservative, SchedMode::DependencyGraph];

fn checked_kernel(k: &SplashKernel, sched_mode: SchedMode) -> CompiledSass {
    let s = k.sass(CompileOptions { sched_mode, ..Default::default() }).unwrap();
    let q = s.to_qmd_desc().unwrap();
    assert_eq!(s.arch, SassArch::Sm120);
    assert_eq!(q.local_mem_bytes, 0, "{} spilled", k.name);
    assert_eq!(q.workgroup, k.ir.workgroup);
    assert!((1..=128).contains(&q.reg_count));
    assert_eq!(q.param_cbank_offset, 0x380);
    assert_eq!(q.param_size, s.layout.push_size);
    assert_eq!(q.cbuf0_size, (0x380 + q.param_size).next_multiple_of(256));
    assert_eq!(q.shared_bytes_total, 0x400 + s.static_shared_bytes + s.dynamic_shared_bytes);
    assert!(!q.exit_offsets.is_empty());
    let image = s.to_cubin().unwrap();
    let elf = ElfView::parse(&image).unwrap();
    assert_eq!(u32::from_le_bytes(image[48..52].try_into().unwrap()), 0x0600_7804);
    let text = elf.section(".text.kernel_main").unwrap();
    assert_eq!(text.size, u64::from(q.code_bytes_len));
    assert_eq!(elf.data(text), s.code_bytes());
    assert_eq!(elf.section(".nv.constant0.kernel_main").unwrap().size, u64::from(0x380 + q.param_size));
    let info = parse_nv_info(elf.data(elf.section(".nv.info").unwrap())).unwrap();
    for (attr, value) in [(eiattr::REGCOUNT, u32::from(q.reg_count)), (eiattr::FRAME_SIZE, 0), (eiattr::MIN_STACK_SIZE, 0)] {
        let expected = [text.info.to_le_bytes(), value.to_le_bytes()].concat();
        assert!(info.iter().any(|a| a.attr == attr && a.payload == expected));
    }
    let mut exits = Vec::new();
    for (index, &word) in s.words.iter().enumerate() {
        let pc = index as u32 * 16;
        let inst = decode(word, pc).unwrap().inst;
        if inst.opc == Opc::Exit { exits.push(pc); }
    }
    assert_eq!(exits, q.exit_offsets);
    s
}

fn check_document(src: &str, names: &[&str]) {
    for k in compile_splash(src, names).unwrap() {
        for mode in MODES {
            checked_kernel(&k, mode);
        }
    }
}

#[test]
fn unit_deepseek_v41_sass_single_pass_mhc() {
    check_document(MHC, &["mhc_single_pass_pre_rms_f32", "mhc_single_pass_post_next_pre_f32"]);
}

#[test]
fn unit_deepseek_v41_sass_csa2_and_engram() {
    check_document(CSA2, &[
        "csa2_quantize_kv_fp4", "csa2_sparse_attn_d512_fp4", "csa2_indexer_score_f32",
        "csa2_select_topk_i32", "engram_gate_inject_f32",
    ]);
}

#[test]
fn unit_deepseek_v41_sass_moe_router_and_fp8() {
    check_document(MOE, &["moe_router_topk_f32", "mmv_f8e4m3", "mul_mat_id_mmvq_f8e4m3", "moe_grouped_gemm_f8e4m3"]);
}

#[test]
fn unit_deepseek_v41_sass_moe_indexed_iq() {
    check_document(MOE, &["mul_mat_id_mmvq_iq3s", "mul_mat_id_mmvq_iq3xxs", "mul_mat_id_mmvq_iq2s", "mul_mat_id_mmvq_iq2xs"]);
}

#[test]
fn unit_deepseek_v41_sass_moe_grouped_iq() {
    check_document(MOE, &["moe_grouped_gemm_iq3s", "moe_grouped_gemm_iq3xxs", "moe_grouped_gemm_iq2s", "moe_grouped_gemm_iq2xs"]);
}

#[test]
fn unit_deepseek_v41_sass_iq_rows_and_matvec() {
    check_document(CORE, &[
        "dequant_bf16_iq3xxs", "dequant_bf16_iq2s", "dequant_bf16_iq2xs",
        "get_rows_iq3xxs", "get_rows_iq2s", "get_rows_iq2xs",
    ]);
    check_document(MMVQ, &["mmvq_q81_iq3xxs", "mmvq_q81_iq2s", "mmvq_q81_iq2xs"]);
}

#[test]
fn unit_deepseek_v41_sass_moe_iq_fused_swiglu_limit() {
    // The default specialization prunes SiLU and the clamp before lowering.
    let fused = MOE.replace("fuse_swiglu: 0", "fuse_swiglu: 1");
    let names = [
        "mul_mat_id_mmvq_iq3xxs", "mul_mat_id_mmvq_iq2s", "mul_mat_id_mmvq_iq2xs",
        "moe_grouped_gemm_iq3xxs", "moe_grouped_gemm_iq2s", "moe_grouped_gemm_iq2xs",
    ];
    for k in compile_splash(&fused, &names).unwrap() {
        for mode in MODES {
            let s = checked_kernel(&k, mode);
            assert!(s.layout.slot(LiveId::from_str("swiglu_limit")).is_some());
            assert!(s.words.iter().enumerate().any(|(i, &word)| {
                decode(word, i as u32 * 16).unwrap().inst.opc == Opc::Mufu(MufuFn::Ex2)
            }), "{} missing SiLU", k.name);
        }
    }
}

// Execute one thread of QUANT_PAIRS from the decoded physical instructions.
// Its source and destination occupy consecutive ranges of the test memory.
fn execute(code: &[PhysInst], bank: &[u8], input: [u32; 4]) -> [u32; 8] {
    let mut mem = [0xdead_beef; 12];
    mem[..4].copy_from_slice(&input);
    let mut regs = [None; 255];
    let mut preds = [None; 7];
    for i in code {
        assert!(i.guard.is_none());
        let read = |r: Option<u8>| r.map_or(0u32, |r| regs[r as usize].expect("undefined register"));
        let (a, c) = (read(i.a), read(i.c));
        let b = match i.b { Src::Zero => 0, Src::Imm(n) => n, Src::Reg(r) => read(Some(r)) };
        let result = match i.opc {
            Opc::Exit => return mem[4..].try_into().unwrap(),
            Opc::Nop | Opc::LdcuDesc { .. } => continue,
            Opc::S2R(SpecialReg::CtaIdX) => 0,
            Opc::Ldc { offset, wide: true } => {
                let at = offset as usize;
                let d = i.d.unwrap() as usize;
                regs[d + 1] = Some(u32::from_le_bytes(bank[at+4..at+8].try_into().unwrap()));
                u32::from_le_bytes(bank[at..at+4].try_into().unwrap())
            }
            Opc::IMadWide { signed: false } => {
                let base = i.c.map_or(0, |r| u64::from(read(Some(r + 1))) << 32 | u64::from(c));
                let addr = u64::from(a) * u64::from(b) + base;
                regs[i.d.unwrap() as usize + 1] = Some((addr >> 32) as u32);
                addr as u32
            }
            Opc::Ldg { width: MemWidth::B32, offset } | Opc::Stg { width: MemWidth::B32, offset } => {
                assert_eq!(read(Some(i.a.unwrap() + 1)), 0);
                let addr = a.wrapping_add_signed(offset) as usize;
                assert_eq!(addr % 4, 0);
                if i.opc.is_store() {
                    mem[addr / 4] = b;
                    continue;
                }
                mem[addr / 4]
            }
            Opc::Mov => b,
            Opc::IMad { .. } => a.wrapping_mul(b).wrapping_add(c),
            Opc::IAdd { wide: false, neg_a: false, neg_b: false } | Opc::IAdd3 => a.wrapping_add(b).wrapping_add(c),
            Opc::IMnmx { signed: false, max: false } => a.min(b),
            Opc::Shf(ShfKind::RightU32) if i.a.is_none() => c >> b,
            Opc::Lop3 { lut } => {
                let mut v = 0;
                for bit in 0..32 {
                    let index = ((a >> bit & 1) << 2) | ((b >> bit & 1) << 1) | (c >> bit & 1);
                    v |= u32::from(lut >> index & 1) << bit;
                }
                v
            }
            Opc::I2F { signed: false } => (b as f32).to_bits(),
            Opc::FMul { rz: false } => (f32::from_bits(a) * f32::from_bits(b)).to_bits(),
            Opc::FAdd { neg_a: false, neg_b: false, abs_a: false } => (f32::from_bits(a) + f32::from_bits(b)).to_bits(),
            Opc::ISetp { cmp, signed: false, logic: PredLogic::And } if i.ps.is_none() => {
                preds[i.pd.unwrap() as usize] = Some(match cmp {
                    ICmp::Eq => a == b, ICmp::Lt => a < b, ICmp::Gt => a > b,
                    _ => panic!("unexpected comparison {cmp:?}"),
                });
                continue;
            }
            Opc::Sel => {
                let (p, neg) = i.ps.unwrap();
                if preds[p as usize].expect("undefined predicate") ^ neg { a } else { b }
            }
            _ => panic!("unexpected quantization instruction {i:?}"),
        };
        regs[i.d.unwrap() as usize] = Some(result);
    }
    panic!("missing EXIT")
}

fn fp8(code: u32) -> f32 {
    let exp = (code >> 3) & 15;
    let frac = (code & 7) as f32;
    if code & 127 == 127 { return f32::from_bits(0x7fff_ffff); }
    let mag = if exp == 0 { frac / 512.0 } else { (1.0 + frac / 8.0) * 2f32.powi(exp as i32 - 7) };
    if code & 128 != 0 { -mag } else { mag }
}

const FP4: [f32; 8] = [0.0, 0.5, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0];

fn fp4(code: u32) -> f32 {
    let mag = FP4[(code & 7) as usize];
    if code & 8 != 0 { -mag } else { mag }
}

#[test]
fn unit_deepseek_v41_sass_quant_pairs_from_encoded_sm120() {
    let src = format!("{{ quant_pairs: {} }}", ml_programs::QUANT_PAIRS);
    let k = compile_splash(&src, &["quant_pairs"]).unwrap().remove(0);
    for mode in MODES {
        let s = checked_kernel(&k, mode);
        let mut bank = Cbuf0Writer::new(&s.to_qmd_desc().unwrap());
        bank.write_grid_meta([1, 1, 1]).unwrap();
        bank.write_params(&s.layout, &[(LiveId::from_str("src"), 0), (LiveId::from_str("dst"), 16)]).unwrap();
        let code: Vec<_> = s.words.iter().enumerate().map(|(i, &w)| decode(w, 16 * i as u32).unwrap().inst).collect();
        let run = |input| execute(&code, bank.bytes(), input);
        for i in 0..256 {
            let pair = i | ((255 - i) << 8);
            let row = run([0xdead_0000 | i, 0xbeef_0000 | pair, 0, 0]);
            assert_eq!(row[..3], [fp4(i).to_bits(), fp4(i >> 4).to_bits(), i], "E2M1 {i:02x}");
            assert_eq!(row[4..6], [fp8(i).to_bits(), fp8(255 - i).to_bits()], "E4M3FN {pair:04x}");
            // Both NaN encodings unpack to the same positive quiet NaN.
            let canonical = |v| if v == 255 { 127 } else { v };
            assert_eq!(row[6], canonical(i) | (canonical(255 - i) << 8));
        }
        // Every midpoint and its immediate f32 neighbours, including the
        // subnormal/normal boundary and carries into the next exponent.
        for (out, width, max, value) in [(3, 4, 7, fp4 as fn(u32) -> f32), (7, 8, 126, fp8)] {
            let check = |x: f32, expected: u32| {
                let row = run([0, 0, x.to_bits(), (-x).to_bits()]);
                let negative = expected | (1 << (width - 1));
                assert_eq!(row[out], expected | (negative << width), "{mode:?} FP{width} {x:?}");
            };
            for i in 0..max {
                let mid = (value(i) + value(i + 1)) * 0.5;
                check(f32::from_bits(mid.to_bits() - 1), i);
                check(mid, i + (i & 1));
                check(f32::from_bits(mid.to_bits() + 1), i + 1);
            }
            check(0.0, 0);
            check(f32::from_bits(1), 0);
            for x in [value(max), value(max) * 2.0, f32::MAX, f32::INFINITY] { check(x, max); }
        }
        for nan in [0x7f80_0001, 0x7fc0_0000, 0x7fff_ffff] {
            let row = run([0, 0, nan, nan | 0x8000_0000]);
            assert_eq!(row[3], 0x77);
            assert_eq!(row[7], 0x7f7f);
        }
    }
}
