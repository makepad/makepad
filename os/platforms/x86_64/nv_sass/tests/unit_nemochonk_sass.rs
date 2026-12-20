//! CPU-only SM120 gate for the NemoChonk CUDA kernels and their expert
//! formats: every specialization the CUDA backend preloads lowers to a CUBIN
//! and QMD without local memory.
mod common;

use common::{compile_splash, SplashKernel};
use makepad_os_nv_sass::cubin::{eiattr, parse_nv_info, ElfView};
use makepad_os_nv_sass::isa::disasm::decode;
use makepad_os_nv_sass::isa::MufuFn;
use makepad_os_nv_sass::{CompileOptions, CompiledSass, Opc, SassArch, SchedMode};

const NEMOCHONK: &str = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_nemochonk.splash");
const MOE: &str = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_moe.splash");
const CORE: &str = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_core.splash");
const MMVQ: &str = include_str!("../../../../../libs/ai/cuda/kernels/splash/llm_mmvq.splash");
const CACHE: [&str; 2] = ["nemochonk_indexer_score_f32", "nemochonk_sparse_mqa_d256"];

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
        if decode(word, pc).unwrap().inst.opc == Opc::Exit { exits.push(pc); }
    }
    assert_eq!(exits, q.exit_offsets);
    s
}

/// Sets field defaults the way the CUDA backend's kernel keys do.
fn specialize(src: &str, fields: &[(&str, u32)]) -> String {
    let mut out = src.to_owned();
    for (field, value) in fields {
        let default = format!("{field}: 0");
        assert_eq!(out.matches(&default).count(), 1, "{field} default");
        out = out.replacen(&default, &format!("{field}: {value}"), 1);
    }
    out
}

/// Gates `names` under both schedulers; returns the dependency-graph build.
fn check(src: &str, names: &[&str]) -> Vec<CompiledSass> {
    let kernels = compile_splash(src, names).unwrap();
    assert_eq!(kernels.len(), names.len());
    kernels.iter().map(|k| {
        checked_kernel(k, SchedMode::Conservative);
        checked_kernel(k, SchedMode::DependencyGraph)
    }).collect()
}

fn has_exp(s: &CompiledSass) -> bool {
    s.words.iter().enumerate().any(|(i, &word)| {
        decode(word, i as u32 * 16).unwrap().inst.opc == Opc::Mufu(MufuFn::Ex2)
    })
}

#[test]
fn unit_nemochonk_sass_wide_residual_and_gdp() {
    let names = [
        "wide_res_read_rms_f32", "wide_res_write_f32", "gdp_recurrence_r3_d128_v64",
        "gdp_gate_norm_f32", "nemochonk_select_topk_2048_i32",
    ];
    let f32_mix = check(NEMOCHONK, &names);
    let bf16_mix = check(&specialize(NEMOCHONK, &[("bf16", 1)]), &["wide_res_write_f32"]);
    assert_ne!(f32_mix[1].code_bytes(), bf16_mix[0].code_bytes());
}

#[test]
fn unit_nemochonk_sass_sparse_attention_caches() {
    // F16, E4M3 and E4M3 with a separate per-position scale.
    let kinds: [&[(&str, u32)]; 3] = [&[], &[("fp8", 1)], &[("fp8", 1), ("scaled", 1)]];
    let builds: Vec<_> = kinds.into_iter()
        .map(|fields| check(&specialize(NEMOCHONK, fields), &CACHE))
        .collect();
    for (i, name) in CACHE.iter().enumerate() {
        let [f16, fp8, scaled] = [0, 1, 2].map(|b| builds[b][i].code_bytes());
        assert!(f16 != fp8 && fp8 != scaled && f16 != scaled, "{name} specializations coincide");
    }
}

#[test]
fn unit_nemochonk_sass_moe_router_and_relu_squared() {
    check(MOE, &["moe_router_topk_f32", "relu_sqr_clamp_f32"]);
}

#[test]
fn unit_nemochonk_sass_moe_expert_formats() {
    let names = [
        "mul_mat_id_mmvq_mxfp4", "mul_mat_id_mmvq_q2k", "mul_mat_id_mmvq_iq2xxs",
        "moe_grouped_gemm_mxfp4", "moe_grouped_gemm_q2k", "moe_grouped_gemm_iq2xxs",
    ];
    // Down projections are linear; up projections fuse the clamped ReLU squared.
    let linear = check(MOE, &names);
    let relu_sqr = check(&specialize(MOE, &[("act_mode", 2)]), &names);
    for ((name, down), up) in names.iter().zip(&linear).zip(&relu_sqr) {
        assert_ne!(down.code_bytes(), up.code_bytes(), "{name}");
        assert!(has_exp(up), "{name} missing the clamped ReLU squared");
    }
}

#[test]
fn unit_nemochonk_sass_expert_rows_and_matvec() {
    check(CORE, &[
        "dequant_bf16_mxfp4", "dequant_bf16_q2k", "dequant_bf16_iq2xxs",
        "get_rows_mxfp4", "get_rows_q2k", "get_rows_iq2xxs",
    ]);
    check(MMVQ, &["mmvq_q81_mxfp4", "mmvq_q81_q2k", "mmvq_q81_iq2xxs"]);
}
