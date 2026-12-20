//! Dev-only calibration probe of the SM120 (Blackwell GB202) instruction encoding, run on a
//! Linux box with an sm_120 GPU: it links tiny PTX micro-kernels with the driver's own JIT
//! (`cuLink*` in libcuda.so.1), and dumps each resulting CUBIN: its ELF header, sections,
//! `.nv.info` records, symbols and every 128-bit instruction word as `[lo, hi]`. When the
//! toolkit's disassembler is present (`NVDISASM`, `/opt/cuda/bin/nvdisasm` or on the PATH), its
//! listing of the same CUBIN is printed beside it to cross-check our decoder.
//!
//! This is the bit oracle the encoder (`src/isa/sm120.rs`) is checked against. The compiler
//! itself never loads libcuda, never links PTX and never runs a toolkit binary.
//!
//! `cargo run --release --example sm120_probe [filter]`; output files go to `$PROBE_OUT`
//! (default `target/sm120_probe`).

#[path = "../tests/common/mod.rs"]
mod common;
use common::cuda_ffi;

use makepad_os_nv_sass::cubin::{parse_nv_info, ElfView};
use std::fmt::Write as _;
use std::path::PathBuf;

const HEADER: &str = ".version 8.7\n.target sm_120\n.address_size 64\n";

/// A micro-kernel: name, extra declarations, parameter list, body.
struct Case {
    name: &'static str,
    decl: &'static str,
    params: &'static str,
    body: String,
}

fn kernel(c: &Case) -> String {
    format!(
        "{HEADER}{}\n.visible .entry kernel_main({})\n{{\n .reg .u64 %rd<64>;\n .reg .b32 %r<128>;\n .reg .f32 %f<128>;\n .reg .pred %p<16>;\n .reg .b16 %h<16>;\n{}\n ret;\n}}\n",
        c.decl, c.params, c.body
    )
}

/// Loads `n` u32 inputs a0.. from the buffer at p0 (so nothing folds), as %r1..%rn / %f1..%fn.
fn inputs(n: usize, float: bool) -> String {
    let mut s = String::from(" ld.param.u64 %rd1, [p0];\n");
    for i in 0..n {
        if float {
            writeln!(s, " ld.global.f32 %f{}, [%rd1+{}];", i + 1, i * 4).unwrap();
        } else {
            writeln!(s, " ld.global.u32 %r{}, [%rd1+{}];", i + 1, i * 4).unwrap();
        }
    }
    s
}

// Each lane owns 1 KiB of global input/output. All 32 lanes reach every warp instruction.
const LANE_INPUT: &str = "
    ld.param.u64 %rd1, [p0];
    mov.u32 %r90, %laneid;
    mad.wide.u32 %rd1, %r90, 1024, %rd1;
    ld.global.v4.b32 {%r1, %r2, %r3, %r4}, [%rd1];
    mov.b32 %f1, %r1;
    mov.b32 %f2, %r2;
    mov.b32 %f3, %r3;
";

fn s3c_case(name: &'static str, instructions: &str) -> Case {
    Case { name, params: ".param .u64 p0", decl: "", body: format!("{LANE_INPUT}{instructions}") }
}

fn tensor_case(name: &'static str, dtype: &str) -> Case {
    let mut body = String::from(LANE_INPUT);
    body.push_str("
        mov.u32 %r91, sm;
        mad.lo.u32 %r91, %r90, 16, %r91;
        st.shared.v4.b32 [%r91], {%r1, %r2, %r3, %r4};
        st.shared.v4.b32 [%r91+512], {%r3, %r4, %r1, %r2};
        bar.sync 0;
    ");
    for (j, (count, trans)) in [(1, ""), (1, ".trans"), (2, ""), (2, ".trans"), (4, ""), (4, ".trans")].iter().enumerate() {
        let start = 10 + 4*j;
        let regs = (start..start+count).map(|r| format!("%r{r}")).collect::<Vec<_>>().join(", ");
        let offset = if trans.is_empty() { 0 } else { 512 };
        writeln!(body, "ldmatrix.sync.aligned.m8n8.x{count}{trans}.shared.b16 {{{regs}}}, [%r91+{offset}];").unwrap();
        for r in start..start+count {
            writeln!(body, "st.global.b32 [%rd1+{}], %r{r};", 4*r).unwrap();
        }
    }
    body.push_str("ld.global.v4.f32 {%f4,%f5,%f6,%f7}, [%rd1+16];");
    let mma = format!("mma.sync.aligned.m16n8k16.row.col.f32.{dtype}.{dtype}.f32");
    let a = "{%r26,%r27,%r28,%r29}";
    let b = "{%r30,%r31}";
    let mut tuple = String::from("{%f4,%f5,%f6,%f7}");
    // Distinct live accumulators force the driver to exhibit both separate and tied tuples.
    for i in 0..8 {
        let n = 12 + 4*i;
        let dst = format!("{{%f{n},%f{},%f{},%f{}}}", n+1, n+2, n+3);
        let source = if i < 4 { "{%f4,%f5,%f6,%f7}" } else { &tuple };
        let rhs = if i < 4 { format!("{{%r{},%r{}}}", 18 + 4*(i/2), 19 + 4*(i/2)) } else { b.into() };
        let lhs = if i == 1 || i == 3 { "{%r30,%r31,%r32,%r33}" } else { a };
        writeln!(body, "{mma} {dst}, {lhs}, {rhs}, {source};").unwrap();
        tuple = dst;
    }
    for i in 0..8 {
        let n = 12 + 4*i;
        writeln!(body, "st.global.v4.f32 [%rd1+{}], {{%f{n},%f{},%f{},%f{}}};", 256 + 16*i, n+1, n+2, n+3).unwrap();
    }
    Case { name, decl: ".shared .align 16 .b8 sm[2048];", params: ".param .u64 p0", body }
}

fn tensor_register_sweep(name: &'static str, dtype: &str) -> Case {
    mma_sweep(name, &format!("mma.sync.aligned.m16n8k16.row.col.f32.{dtype}.{dtype}.f32"), None)
}

// The two scale registers remain independent and live alongside each A/B/C tuple.
// Vary one selector at a time before combining them in the last few instructions.
fn mma_sweep(name: &'static str, mma: &str, scales: Option<bool>) -> Case {
    fn tuple(prefix: &str, start: usize, n: usize) -> String {
        let regs: Vec<_> = (start..start+n).map(|i| format!("{prefix}{i}")).collect();
        format!("{{{}}}", regs.join(","))
    }
    let mut case = s3c_case(name, ".reg .b32 qa<40>, qb<20>; .reg .f32 qc<40>, qd<40>;");
    for (reg, words, base) in [("qa", 40, 0), ("qb", 20, 160), ("qc", 40, 240)] {
        for i in 0..words {
            writeln!(case.body, "ld.volatile.global.b32 {reg}{i}, [%rd1+{}];", base+4*i).unwrap();
        }
    }
    let tail = |i: usize| {
        let Some(four) = scales else { return String::new() };
        let (ba, ta, bb, tb) = [
            (0,0,0,0), (0,1,0,0), (0,0,0,1), (0,0,0,2), (0,0,0,3),
            (2,0,0,0), (0,0,2,0), (2,1,2,3), (0,1,0,1), (0,0,0,0),
        ][i];
        let (ba,bb) = if four { (0,0) } else { (ba,bb) };
        format!(", %r{}, {{{ba},{ta}}}, %r{}, {{{bb},{tb}}}", 10+i, 20+i)
    };
    if scales.is_some() {
        for i in 0..20 {
            writeln!(case.body, "ld.volatile.global.b32 %r{}, [%rd1+{}];", 10+i, 400+4*i).unwrap();
        }
    }
    case.body.push_str("bar.sync 0;\n");
    for i in 0..10 {
        let (a,b,c,d) = (tuple("qa",4*i,4),tuple("qb",2*((i+3)%10),2),tuple("qc",4*i,4),tuple("qd",4*i,4));
        writeln!(case.body, "{mma} {d}, {a}, {b}, {c}{};", tail(i)).unwrap();
    }
    // A runtime warp-uniform loop retains the previous D as the next C. Keep both the
    // unmodified C and final D observable so disassembly can distinguish the tied operands.
    let (a,b,d) = (tuple("qa",0,4), tuple("qb",0,2), tuple("qd",0,4));
    case.body.push_str("
        ld.param.u64 %rd2, [p0];
        ld.volatile.global.u32 %r60, [%rd2+992];
        and.b32 %r60, %r60, 3;
        add.u32 %r60, %r60, 2;
        L_accumulate:
    ");
    writeln!(case.body, "{mma} {d}, {a}, {b}, {d}{};", tail(0)).unwrap();
    case.body.push_str("sub.u32 %r60,%r60,1; setp.ne.u32 %p1,%r60,0; @%p1 bra L_accumulate;\n");
    for i in 0..10 {
        for (reg, base) in [("qc", 512), ("qd", 672)] {
            writeln!(case.body, "st.volatile.global.v4.f32 [%rd1+{}], {};", base+16*i, tuple(reg,4*i,4)).unwrap();
        }
    }
    case
}

// PTX register numbers are virtual. Vary simultaneous live tuples and retain the actual
// physical operands from disassembly. Volatile loads and the barrier keep inputs live together.
fn register_sweep(name: &'static str, op: &str) -> Case {
    let mut case = s3c_case(name, ".reg .b32 x<32>, y<32>, z<32>, result<32>;");
    for i in 0..32 {
        for (group, base) in [("x", 0), ("y", 128), ("z", 256)] {
            writeln!(case.body, "ld.volatile.global.b32 {group}{i}, [%rd1+{}];", base+4*i).unwrap();
        }
    }
    case.body.push_str("bar.sync 0;\n");
    for i in 0..32 {
        let d = format!("result{i}");
        let a = format!("x{i}");
        let b = format!("y{}", (i+7)%32);
        let c = format!("z{}", (i+19)%32);
        match op {
            "add" => {
                writeln!(case.body, "add.u32 {d}, {a}, {b};").unwrap();
                writeln!(case.body, "add.u32 {d}, {d}, {c};").unwrap();
            }
            "add_imm" => {
                writeln!(case.body, "add.u32 {d}, {a}, {b};").unwrap();
                writeln!(case.body, "add.u32 {d}, {d}, 0x1234;").unwrap();
            }
            "prmt" => writeln!(case.body, "prmt.b32 {d}, {a}, {b}, {c};").unwrap(),
            "idp" => writeln!(case.body, "dp4a.u32.s32 {d}, {a}, {b}, {c};").unwrap(),
            "idp_imm" => writeln!(case.body, "dp4a.u32.u32 {d}, {a}, 0x01010101, {c};").unwrap(),
            "popc" => writeln!(case.body, "popc.b32 {d}, {a};").unwrap(),
            "hmul" => writeln!(case.body, "mul.f16x2 {d}, {a}, {b};").unwrap(),
            "f16" | "bf16" => writeln!(case.body, "cvt.rn.{op}x2.f32 {d}, {b}, {a};").unwrap(),
            "f2f" => {
                writeln!(case.body, "mov.b32 {{%h1,%h2}}, {a};").unwrap();
                writeln!(case.body, "cvt.f32.f16 {d}, %h{};", 1+i%2).unwrap();
            }
            _ => unreachable!(),
        }
    }
    for i in 0..32 {
        writeln!(case.body, "st.volatile.global.b32 [%rd1+{}], result{i};", 512 + 4*i).unwrap();
    }
    case
}

// Distinguish an instruction immediate from a constant promoted to a uniform register.
// Each constant is consumed once. Varying all four bytes also rules out byte broadcasts.
fn dp4a_constants() -> Case {
    let mut case = s3c_case("dp4a_literal_sweep", "");
    for i in 0..64u32 {
        let literal = if i == 0 { 0x01010101 } else { i.wrapping_mul(0x9e3779b9) };
        writeln!(case.body, "ld.volatile.global.b32 %r1, [%rd1+{}];", 4*i).unwrap();
        writeln!(case.body, "dp4a.u32.u32 %r2, %r1, {literal:#010x}, %r3;").unwrap();
        writeln!(case.body, "st.volatile.global.b32 [%rd1+{}], %r2;", 512 + 4*i).unwrap();
    }
    case
}

fn latency_chain(name: &'static str, op: &str, float: bool) -> Case {
    let mut case = s3c_case(name, "");
    let (acc, t) = if float { ("%f1", "f32") } else { ("%r1", "u32") };
    // Feeding each result straight into the next instance exposes the scheduled dependency.
    for i in 0..8 {
        writeln!(case.body, "{}", op.replace("$b", if i%2 == 0 { "%r2" } else { "%r3" })).unwrap();
    }
    writeln!(case.body, "st.global.{t} [%rd1+64], {acc};").unwrap();
    case
}

fn s3c_cases() -> Vec<Case> {
    let half = s3c_case("f16_bf16", "
        mov.b32 {%h1, %h2}, %r1;
        cvt.f32.f16 %f10, %h1;
        cvt.f32.f16 %f11, %h2;
        cvt.rn.f16.f32 %h3, %f2;
        cvt.rn.bf16.f32 %h4, %f3;
        cvt.rn.f16x2.f32 %r10, %f2, %f1;
        cvt.rn.bf16x2.f32 %r11, %f2, %f1;
        mul.f16x2 %r12, %r1, %r2;
        add.f16x2 %r13, %r1, %r2;
        st.global.v2.f32 [%rd1+64], {%f10, %f11};
        st.global.b16 [%rd1+72], %h3;
        st.global.b16 [%rd1+74], %h4;
        st.global.v4.b32 [%rd1+80], {%r10, %r11, %r12, %r13};
    ");
    let dot = s3c_case("dp4a_bitops", "
        dp4a.u32.u32 %r10, %r1, %r2, %r3;
        dp4a.s32.s32 %r11, %r1, %r2, %r3;
        dp4a.u32.s32 %r12, %r1, %r2, %r3;
        dp4a.u32.u32 %r13, %r1, 0x01010101, %r3;
        prmt.b32 %r14, %r1, %r2, %r3;
        prmt.b32 %r15, %r1, %r2, 0x5410;
        popc.b32 %r16, %r1;
        st.global.v4.b32 [%rd1+64], {%r10,%r11,%r12,%r13};
        st.global.v2.b32 [%rd1+80], {%r14,%r15};
        st.global.b32 [%rd1+88], %r16;
    ");
    let add = s3c_case("iadd3", "
        add.u32 %r10, %r1, %r2;
        add.u32 %r11, %r10, %r3;
        add.u32 %r12, %r10, 0x1234;
        st.global.v2.b32 [%rd1+64], {%r11,%r12};
    ");
    let mut latency = s3c_case("latency_sweep", "
        mov.b32 {%h1,%h2}, %r1;
        cvt.f32.f16 %f10, %h1;
        add.rn.f32 %f10, %f10, %f1;
        cvt.rn.f16x2.f32 %r14, %f10, %f2;
        st.global.b32 [%rd1+64], %r14;
        mov.f32 %f11, %f1;
        mov.u32 %r10, %r1;
        mov.u32 %r11, %r1;
        mov.u32 %r12, %r1;
    ");
    for _ in 0..8 {
        latency.body.push_str("
            fma.rn.f32 %f11, %f11, %f2, %f3;
            add.rn.f32 %f10, %f10, %f2;
            mad.lo.u32 %r10, %r10, %r2, %r3;
            dp4a.u32.s32 %r11, %r1, %r2, %r11;
            add.u32 %r12, %r12, %r2;
            add.u32 %r12, %r12, %r3;
        ");
    }
    latency.body.push_str("
        st.global.v2.f32 [%rd1+72], {%f10,%f11};
        setp.lt.u32 %p1, %r10, %r2;
        selp.u32 %r13, %r1, %r11, %p1;
        st.global.v4.b32 [%rd1+80], {%r10,%r11,%r12,%r13};
        setp.lt.u32 %p2, %r11, %r12;
        @%p2 bra L_done;
        mov.u32 %r15, 0;
        L_loop:
        mad.lo.u32 %r10, %r10, %r2, %r3;
        add.u32 %r15, %r15, 1;
        and.b32 %r16, %r4, 15;
        setp.lt.u32 %p3, %r15, %r16;
        @%p3 bra L_loop;
        st.global.b32 [%rd1+96], %r10;
        L_done:
    ");
    let mut cases = vec![
        half, dot, dp4a_constants(), add, tensor_case("ldsm_hmma_f16", "f16"),
        tensor_case("ldsm_hmma_bf16", "bf16"), tensor_register_sweep("tensor_sweep_f16", "f16"),
        tensor_register_sweep("tensor_sweep_bf16", "bf16"), latency,
    ];
    for (name, op) in [
        ("sweep_iadd3", "add"), ("sweep_iadd3_imm", "add_imm"), ("sweep_prmt", "prmt"),
        ("sweep_idp", "idp"), ("sweep_idp_imm", "idp_imm"), ("sweep_popc", "popc"),
        ("sweep_hmul", "hmul"), ("sweep_pack_f16", "f16"), ("sweep_pack_bf16", "bf16"),
        ("sweep_f2f", "f2f"),
    ] {
        cases.push(register_sweep(name, op));
    }
    cases.extend([
        latency_chain("chain_ffma", "fma.rn.f32 %f1, %f1, %f2, %f3;", true),
        latency_chain("chain_fadd", "add.rn.f32 %f1, %f1, %f2;", true),
        latency_chain("chain_imad", "mad.lo.u32 %r1, %r1, $b, %r4;", false),
        latency_chain("chain_idp", "dp4a.u32.s32 %r1, $b, %r4, %r1;", false),
    ]);
    cases
}

fn cases() -> Vec<Case> {
    let p1 = ".param .u64 p0";
    let p3 = ".param .u64 p0, .param .u32 p1, .param .u32 p2";
    let mut v = Vec::new();
    v.push(Case { name: "canary", decl: "", params: p1, body: " ld.param.u64 %rd1, [p0];\n mov.u32 %r1, 0x1337BEEF;\n st.global.u32 [%rd1], %r1;".into() });
    // Separate kernels keep the JIT from folding the default and explicit zero together.
    // Vary the handle by lane to expose any driver grouping through a uniform register.
    for (name, op, args) in [
        ("tex_sm120_default", "tex", ""),
        ("tex_sm120_zero", "tex.level", ", 0f00000000"),
        ("tex_sm120_level", "tex.level", ", %f3"),
        ("tex_sm120_grad", "tex.grad", ", {%f3,%f4}, {%f5,%f6}"),
    ] {
        let mut body = String::from(" ld.param.u64 %rd1, [p0];\n mov.u32 %r1, %tid.x;\n mad.wide.u32 %rd1, %r1, 64, %rd1;\n");
        for i in 0..6 {
            writeln!(body, " ld.global.f32 %f{}, [%rd1+{}];", i + 1, i * 4).unwrap();
        }
        writeln!(body, " ld.global.u64 %rd2, [%rd1+24];").unwrap();
        writeln!(body, " {op}.2d.v4.f32.f32 {{%f7,%f8,%f9,%f10}}, [%rd2, {{%f1,%f2}}]{args};").unwrap();
        writeln!(body, " st.global.v4.f32 [%rd1+32], {{%f7,%f8,%f9,%f10}};").unwrap();
        v.push(Case { name, decl: "", params: p1, body });
    }
    v.push(Case { name: "canary_param", decl: "", params: p3, body: " ld.param.u64 %rd1, [p0];\n ld.param.u32 %r1, [p1];\n ld.param.u32 %r2, [p2];\n st.global.u32 [%rd1], %r1;\n st.global.u32 [%rd1+4], %r2;".into() });
    v.push(Case { name: "exit_only", decl: "", params: "", body: String::new() });
    // special registers: tid/ctaid/laneid and the c[0x0] words of ntid / nctaid
    let mut b = String::from(" ld.param.u64 %rd1, [p0];\n");
    for (i, sr) in ["%tid.x", "%tid.y", "%tid.z", "%ctaid.x", "%ctaid.y", "%ctaid.z", "%laneid", "%ntid.x", "%ntid.y", "%ntid.z", "%nctaid.x", "%nctaid.y", "%nctaid.z", "%lanemask_lt"].iter().enumerate() {
        writeln!(b, " mov.u32 %r{}, {sr};\n st.global.u32 [%rd1+{}], %r{};", i + 1, i * 4, i + 1).unwrap();
    }
    v.push(Case { name: "sregs", decl: "", params: p1, body: b });
    // integer ALU
    let mut b = inputs(3, false);
    let ops = [
        "add.u32 %r10, %r1, %r2", "sub.u32 %r11, %r1, %r2", "mul.lo.u32 %r12, %r1, %r2", "mad.lo.u32 %r13, %r1, %r2, %r3",
        "and.b32 %r14, %r1, %r2", "or.b32 %r15, %r1, %r2", "xor.b32 %r16, %r1, %r2", "not.b32 %r17, %r1",
        "shl.b32 %r18, %r1, %r2", "shr.u32 %r19, %r1, %r2", "shr.s32 %r20, %r1, %r2", "min.u32 %r21, %r1, %r2",
        "min.s32 %r22, %r1, %r2", "max.u32 %r23, %r1, %r2", "max.s32 %r24, %r1, %r2", "shl.b32 %r25, %r1, 3",
        "add.u32 %r26, %r1, 0x12345", "shr.u32 %r27, %r1, 7", "shr.s32 %r28, %r1, 9", "neg.s32 %r29, %r1",
        "and.b32 %r30, %r1, 0xff00ff", "mul.lo.u32 %r31, %r1, 12345", "sub.u32 %r32, 100, %r1", "abs.s32 %r33, %r1",
        "popc.b32 %r34, %r1", "brev.b32 %r35, %r1", "clz.b32 %r36, %r1", "mul.hi.u32 %r37, %r1, %r2",
    ];
    for (i, op) in ops.iter().enumerate() {
        let d = op.split_whitespace().nth(1).unwrap().trim_end_matches(',');
        writeln!(b, " {op};\n st.global.u32 [%rd1+{}], {d};", 64 + i * 4).unwrap();
    }
    v.push(Case { name: "int_alu", decl: "", params: p1, body: b });
    // integer compares, selects, 64-bit address math
    let mut b = inputs(4, false);
    for (i, cmp) in ["eq.u32", "ne.u32", "lt.u32", "le.u32", "gt.u32", "ge.u32", "lt.s32", "le.s32", "gt.s32", "ge.s32"].iter().enumerate() {
        writeln!(b, " setp.{cmp} %p1, %r1, %r2;\n selp.u32 %r{}, %r3, %r4, %p1;\n st.global.u32 [%rd1+{}], %r{};", 20 + i, 64 + i * 4, 20 + i).unwrap();
    }
    writeln!(b, " setp.lt.u32 %p2, %r1, 77;\n selp.u32 %r40, 5, %r4, %p2;\n st.global.u32 [%rd1+200], %r40;").unwrap();
    writeln!(b, " mul.wide.u32 %rd2, %r1, 4;\n add.u64 %rd3, %rd1, %rd2;\n st.global.u32 [%rd3+256], %r2;").unwrap();
    writeln!(b, " mul.wide.s32 %rd4, %r2, 16;\n add.u64 %rd5, %rd1, %rd4;\n st.global.u32 [%rd5], %r3;").unwrap();
    writeln!(b, " cvt.u64.u32 %rd6, %r3;\n add.u64 %rd7, %rd1, %rd6;\n st.global.u32 [%rd7], %r4;").unwrap();
    v.push(Case { name: "int_cmp_sel_wide", decl: "", params: p1, body: b });
    // predicate logic
    let mut b = inputs(4, false);
    writeln!(b, " setp.lt.u32 %p1, %r1, %r2;\n setp.lt.u32 %p2, %r3, %r4;").unwrap();
    for (i, op) in ["and.pred %p3, %p1, %p2", "or.pred %p3, %p1, %p2", "xor.pred %p3, %p1, %p2", "not.pred %p3, %p1"].iter().enumerate() {
        writeln!(b, " {op};\n selp.u32 %r{}, 1, 0, %p3;\n st.global.u32 [%rd1+{}], %r{};", 20 + i, 64 + i * 4, 20 + i).unwrap();
    }
    v.push(Case { name: "pred_logic", decl: "", params: p1, body: b });
    // f32 ALU
    let mut b = inputs(3, true);
    let ops = [
        "add.f32 %f10, %f1, %f2", "sub.f32 %f11, %f1, %f2", "mul.f32 %f12, %f1, %f2", "fma.rn.f32 %f13, %f1, %f2, %f3",
        "min.f32 %f14, %f1, %f2", "max.f32 %f15, %f1, %f2", "neg.f32 %f16, %f1", "abs.f32 %f17, %f1",
        "add.f32 %f18, %f1, 0f3FC00000", "mul.f32 %f19, %f1, 0f3F000000", "fma.rn.f32 %f20, %f1, 0f40490FDB, %f3",
        "add.rn.f32 %f21, %f1, %f2", "mul.rn.f32 %f22, %f1, %f2", "sub.f32 %f23, 0f3F800000, %f1", "fma.rn.f32 %f24, %f1, %f2, 0f3F800000",
        "neg.f32 %f25, %f2", "fma.rn.f32 %f26, %f1, %f2, %f1",
    ];
    for (i, op) in ops.iter().enumerate() {
        let d = op.split_whitespace().nth(1).unwrap().trim_end_matches(',');
        writeln!(b, " {op};\n st.global.f32 [%rd1+{}], {d};", 64 + i * 4).unwrap();
    }
    v.push(Case { name: "f32_alu", decl: "", params: p1, body: b });
    let mut b = inputs(4, true);
    for (i, cmp) in ["eq", "neu", "lt", "le", "gt", "ge", "ne", "equ", "ltu", "num", "nan"].iter().enumerate() {
        writeln!(b, " setp.{cmp}.f32 %p1, %f1, %f2;\n selp.f32 %f{}, %f3, %f4, %p1;\n st.global.f32 [%rd1+{}], %f{};", 20 + i, 64 + i * 4, 20 + i).unwrap();
    }
    v.push(Case { name: "f32_cmp", decl: "", params: p1, body: b });
    // conversions
    let mut b = inputs(2, false);
    writeln!(b, " mov.b32 %f1, %r1;").unwrap();
    let ops = [
        "cvt.rn.f32.u32 %f10, %r1", "cvt.rn.f32.s32 %f11, %r1", "cvt.rzi.u32.f32 %r12, %f1", "cvt.rzi.s32.f32 %r13, %f1",
        "cvt.rmi.f32.f32 %f14, %f1", "cvt.rpi.f32.f32 %f15, %f1", "cvt.rzi.f32.f32 %f16, %f1", "cvt.rni.f32.f32 %f17, %f1",
        "cvt.rni.s32.f32 %r18, %f1", "cvt.rmi.s32.f32 %r19, %f1", "cvt.rpi.u32.f32 %r20, %f1", "cvt.u32.u8 %r21, %r1",
        "cvt.s32.s8 %r22, %r1", "cvt.s32.s16 %r23, %r1", "cvt.u32.u16 %r24, %r1",
    ];
    for (i, op) in ops.iter().enumerate() {
        let d = op.split_whitespace().nth(1).unwrap().trim_end_matches(',');
        let ty = if d.starts_with("%f") { "f32" } else { "u32" };
        writeln!(b, " {op};\n st.global.{ty} [%rd1+{}], {d};", 64 + i * 4).unwrap();
    }
    v.push(Case { name: "cvt", decl: "", params: p1, body: b });
    // MUFU
    let mut b = inputs(1, true);
    let ops = [
        "ex2.approx.ftz.f32 %f10, %f1", "lg2.approx.ftz.f32 %f11, %f1", "rcp.approx.ftz.f32 %f12, %f1", "rsqrt.approx.ftz.f32 %f13, %f1",
        "sqrt.approx.ftz.f32 %f14, %f1", "sin.approx.ftz.f32 %f15, %f1", "cos.approx.ftz.f32 %f16, %f1", "tanh.approx.f32 %f17, %f1",
    ];
    for (i, op) in ops.iter().enumerate() {
        let d = op.split_whitespace().nth(1).unwrap().trim_end_matches(',');
        writeln!(b, " {op};\n st.global.f32 [%rd1+{}], {d};", 64 + i * 4).unwrap();
    }
    v.push(Case { name: "mufu", decl: "", params: p1, body: b });
    // the driver's own correctly rounded div / sqrt and approximate ex2/lg2 without ftz (for parity)
    let mut b = inputs(2, true);
    writeln!(b, " div.rn.f32 %f10, %f1, %f2;\n st.global.f32 [%rd1+64], %f10;").unwrap();
    v.push(Case { name: "div_rn", decl: "", params: p1, body: b });
    let mut b = inputs(1, true);
    writeln!(b, " sqrt.rn.f32 %f10, %f1;\n st.global.f32 [%rd1+64], %f10;").unwrap();
    v.push(Case { name: "sqrt_rn", decl: "", params: p1, body: b });
    let mut b = inputs(1, true);
    writeln!(b, " ex2.approx.f32 %f10, %f1;\n st.global.f32 [%rd1+64], %f10;\n lg2.approx.f32 %f11, %f1;\n st.global.f32 [%rd1+68], %f11;\n rsqrt.approx.f32 %f12, %f1;\n st.global.f32 [%rd1+72], %f12;").unwrap();
    v.push(Case { name: "mufu_noftz", decl: "", params: p1, body: b });
    // global memory widths
    let b = " ld.param.u64 %rd1, [p0];\n ld.param.u64 %rd2, [p0];\n\
 ld.global.u8 %r1, [%rd1];\n ld.global.s8 %r2, [%rd1+1];\n ld.global.u16 %r3, [%rd1+2];\n ld.global.s16 %r4, [%rd1+4];\n\
 ld.global.v2.u32 {%r5, %r6}, [%rd1+8];\n ld.global.v4.u32 {%r7, %r8, %r9, %r10}, [%rd1+16];\n ld.global.u64 %rd3, [%rd1+32];\n\
 st.global.u8 [%rd1+64], %r1;\n st.global.u16 [%rd1+66], %r3;\n st.global.u32 [%rd1+68], %r2;\n st.global.u32 [%rd1+72], %r4;\n\
 st.global.v2.u32 [%rd1+80], {%r5, %r6};\n st.global.v4.u32 [%rd1+96], {%r7, %r8, %r9, %r10};\n st.global.u64 [%rd1+120], %rd3;\n st.global.u32 [%rd1+128], %r1;";
    v.push(Case { name: "gmem_widths", decl: "", params: p1, body: b.into() });
    // shared memory and CTA barrier
    let b = " ld.param.u64 %rd1, [p0];\n mov.u32 %r1, %tid.x;\n shl.b32 %r2, %r1, 2;\n mov.u32 %r3, sm;\n add.u32 %r4, %r3, %r2;\n\
 st.shared.u32 [%r4], %r1;\n bar.sync 0;\n xor.b32 %r5, %r1, 1;\n shl.b32 %r6, %r5, 2;\n add.u32 %r7, %r3, %r6;\n ld.shared.u32 %r8, [%r7];\n\
 ld.shared.v2.u32 {%r9, %r10}, [%r3+8];\n ld.shared.v4.u32 {%r11, %r12, %r13, %r14}, [%r3+16];\n\
 st.shared.v2.u32 [%r3+512], {%r9, %r10};\n st.shared.v4.u32 [%r3+528], {%r11, %r12, %r13, %r14};\n bar.sync 0;\n ld.shared.u32 %r15, [%r3+516];\n\
 add.u32 %r16, %r8, %r15;\n add.u32 %r17, %r16, %r12;\n mul.wide.u32 %rd2, %r1, 4;\n add.u64 %rd3, %rd1, %rd2;\n st.global.u32 [%rd3], %r17;";
    v.push(Case { name: "smem_bar", decl: ".shared .align 16 .b8 sm[1024];", params: p1, body: b.into() });
    let b = " ld.param.u64 %rd1, [p0];\n mov.u32 %r1, %tid.x;\n shl.b32 %r2, %r1, 2;\n mov.u32 %r3, dsm;\n add.u32 %r4, %r3, %r2;\n\
 st.shared.u32 [%r4], %r1;\n bar.sync 0;\n ld.shared.u32 %r8, [%r3+4];\n st.global.u32 [%rd1], %r8;";
    v.push(Case { name: "smem_dynamic", decl: ".extern .shared .align 16 .b8 dsm[];", params: p1, body: b.into() });
    // warp shuffles and votes
    let b = " ld.param.u64 %rd1, [p0];\n mov.u32 %r1, %tid.x;\n mul.wide.u32 %rd2, %r1, 4;\n add.u64 %rd3, %rd1, %rd2;\n ld.global.u32 %r2, [%rd3];\n\
 shfl.sync.bfly.b32 %r3, %r2, 16, 31, -1;\n shfl.sync.bfly.b32 %r4, %r3, 1, 31, -1;\n shfl.sync.idx.b32 %r5, %r4, %r1, 31, -1;\n\
 shfl.sync.up.b32 %r6, %r5, 3, 0, -1;\n shfl.sync.down.b32 %r7, %r6, 5, 31, -1;\n shfl.sync.idx.b32 %r8, %r7, 0, 31, -1;\n\
 setp.lt.u32 %p1, %r2, 100;\n vote.sync.ballot.b32 %r9, %p1, -1;\n activemask.b32 %r10;\n bar.warp.sync -1;\n\
 add.u32 %r11, %r8, %r9;\n add.u32 %r12, %r11, %r10;\n st.global.u32 [%rd3+4096], %r12;";
    v.push(Case { name: "warp", decl: "", params: p1, body: b.into() });
    // divergent control flow: if/else, a loop, nested, early exit
    let b = " ld.param.u64 %rd1, [p0];\n ld.param.u32 %r20, [p1];\n mov.u32 %r1, %tid.x;\n mul.wide.u32 %rd2, %r1, 4;\n add.u64 %rd3, %rd1, %rd2;\n\
 ld.global.u32 %r2, [%rd3];\n setp.lt.u32 %p1, %r2, %r20;\n @%p1 bra L_then;\n mul.lo.u32 %r3, %r2, 3;\n bra L_join;\nL_then:\n add.u32 %r3, %r2, 7;\nL_join:\n\
 mov.u32 %r4, 0;\n mov.u32 %r5, 0;\nL_head:\n setp.ge.u32 %p2, %r5, %r2;\n @%p2 bra L_end;\n add.u32 %r4, %r4, %r5;\n and.b32 %r6, %r5, 1;\n setp.eq.u32 %p3, %r6, 0;\n @%p3 bra L_cont;\n\
 xor.b32 %r4, %r4, %r3;\nL_cont:\n add.u32 %r5, %r5, 1;\n bra L_head;\nL_end:\n add.u32 %r7, %r4, %r3;\n st.global.u32 [%rd3+4096], %r7;";
    v.push(Case { name: "branch_loop", decl: "", params: p3, body: b.into() });
    let b = " ld.param.u64 %rd1, [p0];\n ld.param.u32 %r20, [p1];\n mov.u32 %r1, %tid.x;\n setp.ge.u32 %p1, %r1, %r20;\n @%p1 bra L_out;\n\
 mul.wide.u32 %rd2, %r1, 4;\n add.u64 %rd3, %rd1, %rd2;\n st.global.u32 [%rd3], %r1;\nL_out:\n";
    v.push(Case { name: "tail_guard", decl: "", params: p3, body: b.into() });
    // unsigned divide / remainder (the driver's own sequence, for reference)
    let mut b = inputs(2, false);
    writeln!(b, " div.u32 %r10, %r1, %r2;\n rem.u32 %r11, %r1, %r2;\n st.global.u32 [%rd1+64], %r10;\n st.global.u32 [%rd1+68], %r11;").unwrap();
    v.push(Case { name: "udiv", decl: "", params: p1, body: b });
    // a uniform loop of fixed count and a 2-deep nest
    let b = " ld.param.u64 %rd1, [p0];\n ld.param.u32 %r20, [p1];\n mov.u32 %r1, %tid.x;\n mov.u32 %r2, 0;\n mov.u32 %r3, 0;\nL_o:\n setp.ge.u32 %p1, %r3, %r1;\n @%p1 bra L_oe;\n\
 mov.u32 %r4, 0;\nL_i:\n setp.ge.u32 %p2, %r4, %r20;\n @%p2 bra L_ie;\n add.u32 %r2, %r2, %r4;\n add.u32 %r4, %r4, 1;\n bra L_i;\nL_ie:\n add.u32 %r3, %r3, 1;\n bra L_o;\nL_oe:\n\
 mul.wide.u32 %rd2, %r1, 4;\n add.u64 %rd3, %rd1, %rd2;\n st.global.u32 [%rd3], %r2;";
    v.push(Case { name: "nested_loops", decl: "", params: p3, body: b.into() });
    v
}

fn dump(out: &mut String, cubin: &[u8]) -> Result<(), String> {
    let elf = ElfView::parse(cubin)?;
    writeln!(out, "elf: osabi={:#x} abiversion={:#x} type={} machine={} version={} flags={:#010x} phoff={:#x} phnum={} size={}",
        elf.osabi, elf.abi_version, elf.e_type, elf.machine, elf.version, elf.flags, elf.phoff, elf.phnum, cubin.len()).unwrap();
    writeln!(out, "header: {}", hex(&cubin[..64])).unwrap();
    for ph in 0..elf.phnum as usize {
        let at = elf.phoff as usize + ph * 56;
        writeln!(out, "phdr[{ph}]: {}", hex(&cubin[at..at + 56])).unwrap();
    }
    for (i, s) in elf.sections.iter().enumerate() {
        writeln!(out, "section[{i}] {:<36} type={:#x} flags={:#x} addr={:#x} off={:#x} size={:#x} link={} info={:#x} align={} entsize={}",
            s.name, s.sh_type, s.flags, s.addr, s.offset, s.size, s.link, s.info, s.align, s.entsize).unwrap();
        let data = elf.data(s);
        if s.name.starts_with(".nv.info") || s.name.starts_with(".nv.compat") {
            match parse_nv_info(data) {
                Ok(attrs) => {
                    for a in attrs {
                        writeln!(out, "    attr fmt={} id={:#04x} payload=[{}]", a.format, a.attr, hex(&a.payload)).unwrap();
                    }
                }
                Err(e) => writeln!(out, "    (unparsed: {e}) {}", hex(data)).unwrap(),
            }
        } else if s.name.starts_with(".nv.constant") || s.name.starts_with(".nv.shared") || s.name.starts_with(".nv.callgraph")
            || s.name.starts_with(".nv.rel") || s.name == ".strtab" || s.name == ".shstrtab" || s.name.starts_with(".nv.prototype")
        {
            writeln!(out, "    data=[{}]", hex(&data[..data.len().min(512)])).unwrap();
        }
        if s.name.starts_with(".text.") {
            for (k, w) in data.chunks_exact(16).enumerate() {
                let lo = u64::from_le_bytes(w[..8].try_into().unwrap());
                let hi = u64::from_le_bytes(w[8..].try_into().unwrap());
                writeln!(out, "    /*{:04x}*/ [{lo:#018x}, {hi:#018x}]", k * 16).unwrap();
            }
        }
    }
    for s in &elf.symbols {
        writeln!(out, "symbol {:<28} info={:#x} other={:#x} shndx={} value={:#x} size={:#x}", s.name, s.info, s.other, s.shndx, s.value, s.size).unwrap();
    }
    Ok(())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")
}

// cuLink can group lanes by handle and emit UR forms even for a varying pointer.
// Check the compiler's register-handle forms separately with the same disassembler.
fn tex_register_forms(dir: &std::path::Path, disasm: &std::path::Path) {
    use makepad_os_nv_sass::isa::{disasm::{decode, text}, isa_for, Opc, PhysInst, SassArch, Src, TexDim, TexLod};
    let isa = isa_for(SassArch::Sm120).unwrap();
    let dim = TexDim::D2;
    let tex = |lod, shadow| Opc::Tex { dim, lod, shadow };
    let ops = [
        tex(TexLod::Auto, false), tex(TexLod::Zero, false), tex(TexLod::Lod, false),
        tex(TexLod::Zero, true), tex(TexLod::Bias, false), Opc::Txd { dim },
    ];
    let words = ops.map(|opc| {
        let inst = PhysInst { opc, guard: None, d: Some(8), a: Some(0), b: Src::Reg(4), c: None, scales: None, pd: None, ps: None };
        isa.encode_inst(&inst, 0, &[]).unwrap()
    });
    let path = dir.join("tex_sm120_register.bin");
    std::fs::write(&path, words.map(|w| w.to_bytes()).as_flattened()).unwrap();
    let result = std::process::Command::new(disasm).args(["-b", "SM120", "-hex"]).arg(path).output().unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let listing = std::str::from_utf8(&result.stdout).unwrap();
    println!("==== tex_sm120 register-handle forms ====\n{listing}");
    for (i, w) in words.iter().enumerate() {
        let asm = text(&decode(*w, i as u32 * 16).unwrap());
        let expected = asm.split("//").next().unwrap().trim();
        let pc = format!("/*{:04x}*/", i * 16);
        assert!(listing.lines().any(|line| line.contains(&pc) && line.contains(expected)), "{pc} {expected}");
    }
}

// Keep the PTX, physical operands, both instruction halves and decoded scheduling controls
// together. PTX names are virtual. Only the disassembled, byte-checked CUBIN is evidence.
fn calibration_listing(dir: &std::path::Path, disasm: &std::path::Path, name: &str, cubin: &[u8]) {
    inspect_words(dir, disasm, name, cubin, |_,_| {});
}

fn inspect_words(dir: &std::path::Path, disasm: &std::path::Path, name: &str, cubin: &[u8],
    mut inspect: impl FnMut(makepad_os_nv_sass::SassWord, &str)) {
    use makepad_os_nv_sass::SassWord;
    let path = dir.join(format!("{name}.cubin"));
    std::fs::write(&path, cubin).unwrap();
    let result = std::process::Command::new(disasm).args(["-hex", "-c"]).arg(path).output().unwrap();
    assert!(result.status.success(), "nvdisasm {name}: {}", String::from_utf8_lossy(&result.stderr));
    let listing = std::str::from_utf8(&result.stdout).unwrap();
    let elf = ElfView::parse(cubin).unwrap();
    let code = elf.data(elf.section(".text.kernel_main").unwrap());
    let mut pc = 0;
    let mut lines = listing.lines();
    let half = |line: &str| u64::from_str_radix(line.rsplit_once("/* 0x").unwrap().1.trim_end_matches(" */").trim(), 16).unwrap();
    while let Some(line) = lines.next() {
        let Some((addr, asm)) = line.trim_start().strip_prefix("/*").and_then(|s| s.split_once("*/")) else { continue };
        let Ok(at) = usize::from_str_radix(addr, 16) else { continue };
        assert_eq!(at, pc, "{name} PC");
        let word = SassWord::from_bytes(&code[pc..pc+16]);
        assert_eq!((half(line), half(lines.next().unwrap())), (word.lo, word.hi), "{name}+{pc:#x}");
        let ctrl = word.ctrl();
        let asm = asm.split("/*").next().unwrap().trim();
        inspect(word, asm);
        println!("{pc:04x} {:016x} {:016x} st={} y={} wr={} rd={} wait={:02x} reuse={:x} | {}",
            word.lo, word.hi, ctrl.stall, u8::from(ctrl.yield_hint), ctrl.wr_bar, ctrl.rd_bar, ctrl.wait_mask,
            ctrl.reuse, asm);
        pc += 16;
    }
    assert_eq!(pc, code.len(), "{name} disassembly coverage");
}

fn s3e_isa(cuda: &cuda_ffi::Cuda, dir: &std::path::Path, disasm: &std::path::Path) -> bool {
    let mut linked = true;
    let mut probe = |name: &str, body: String| {
        let ptx = kernel(&Case { name: "", decl: ".shared .align 16 .b8 sm[16384];", params: ".param .u64 p0", body });
        println!("==== {name} cuLink PTX ====\n{ptx}");
        match cuda.link_ptx_with_level(&ptx, Some(3)) {
            Ok(image) => calibration_listing(dir, disasm, name, &image),
            Err(error) => {
                println!("LINK_REJECT {name} {error}");
                linked = false;
            }
        }
    };
    // Independent lane-varying input addresses and offsets prevent promotion to URs.
    // Loading all the bases first pressures the allocator to show different physical slots.
    let mut addresses = String::from(LANE_INPUT);
    addresses.push_str("mov.u32 %r91, sm; mad.lo.u32 %r91,%r90,512,%r91;\n");
    for i in 0..12 {
        writeln!(addresses, "ld.volatile.global.b32 %r{}, [%rd1+{}]; and.b32 %r{}, %r{}, 16;",
            10+i, 4*i, 10+i, 10+i).unwrap();
        writeln!(addresses, "add.u32 %r{},%r91,%r{}; mad.wide.u32 %rd{},%r{},2,%rd1;",
            22+i, 10+i, 10+i, 10+i).unwrap();
        writeln!(addresses, "ld.volatile.global.b32 %r{}, [%rd1+{}]; ld.volatile.global.b32 %r{}, [%rd1+{}];",
            34+i, 64+4*i, 46+i, 128+4*i).unwrap();
    }
    for (name, cache, width, size, guard, sm_off, gm_off) in [
        ("cg16", "cg", 16, "", "", 0, 0), ("sm16", "cg", 16, "", "", 16, 0),
        ("gm16", "cg", 16, "", "", 0, 16), ("guard", "cg", 16, "", "@%p1 ", 0, 0),
        ("ca8", "ca", 8, "", "", 0, 0), ("ca4", "ca", 4, "", "", 0, 0),
        ("cg16_reg", "cg", 16, ", %r89", "", 0, 0), ("cg16_full", "cg", 16, ", 16", "", 0, 0),
        ("cg16_zero", "cg", 16, ", 0", "", 0, 0), ("ca8_reg", "ca", 8, ", %r89", "", 0, 0),
    ] {
        let mut body = addresses.clone();
        writeln!(body, "setp.lt.u32 %p1,%r90,16; min.u32 %r89,%r1,{width};").unwrap();
        for i in 0..12 {
            writeln!(body, "{guard}cp.async.{cache}.shared.global [%r{}+{sm_off}], [%rd{}+{gm_off}], {width}{size};",
                22+i, 10+i).unwrap();
            // Separate groups sharing an address must be ordered.
            body.push_str("cp.async.commit_group; cp.async.wait_group 0;\n");
        }
        body.push_str("cp.async.wait_all; ld.volatile.shared.b32 %r88,[%r91]; st.global.b32 [%rd1+768],%r88;");
        probe(&format!("async_{name}"), body);
    }
    for count in [0, 1, 2, 4, 8, 16, 32, 63] {
        let mut body = addresses.clone();
        body.push_str("cp.async.cg.shared.global [%r91],[%rd1],16; cp.async.commit_group;\n");
        body.push_str("cp.async.cg.shared.global [%r91+16],[%rd1+16],16; cp.async.commit_group;\n");
        writeln!(body, "cp.async.wait_group {count}; ld.volatile.global.u32 %r88,[%rd1]; cp.async.wait_all;
            ld.volatile.shared.b32 %r87,[%r91]; st.global.v2.b32 [%rd1+768],{{%r87,%r88}};").unwrap();
        probe(&format!("wait_{count}"), body);
    }
    for space in ["global", "shared"] {
        for op in ["add.u32", "add.s32", "add.f32", "min.u32", "min.s32", "max.u32", "max.s32", "exch.b32", "cas.b32"] {
            for used in [true, false] {
                let mut body = addresses.clone();
                for i in 0..12 {
                    let base = if space == "shared" { format!("%r{}", 22+i) } else { format!("%rd{}", 10+i) };
                    let desired = if op == "cas.b32" { format!(", %r{}", 46+i) } else { String::new() };
                    writeln!(body, "atom.{space}.{op} %r{}, [{base}+{}], %r{}{desired};", 58+i, 16*(i%2), 34+i).unwrap();
                }
                if used {
                    for i in 0..12 {
                        writeln!(body, "st.volatile.global.b32 [%rd1+{}], %r{};", 768+4*i, 58+i).unwrap();
                    }
                }
                // Observe the final shared value even when the atomic return is dead.
                body.push_str("bar.sync 0; ld.volatile.shared.b32 %r88,[%r91]; st.global.b32 [%rd1+896],%r88;");
                probe(&format!("atom_{space}_{op}_{used}"), body);
            }
        }
    }
    for (name, mask) in [("full", "0xffffffff"), ("reg", "%r4")] {
        let mut body = String::from(LANE_INPUT);
        writeln!(body, "mov.u32 %r91,sm; mad.lo.u32 %r91,%r90,4,%r91; setp.lt.u32 %p1,%r90,16;
            @%p1 ld.global.b32 %r1,[%rd1+64]; @%p1 st.shared.b32 [%r91],%r1;
            bar.warp.sync {mask}; xor.b32 %r91,%r91,4; ld.volatile.shared.b32 %r2,[%r91]; st.global.b32 [%rd1+768],%r2;").unwrap();
        probe(&format!("warpsync_{name}"), body);
    }
    linked
}

// Follow the driver's multi-instruction lowering of a byte count all the way to memory.
// The addressed source is width-aligned and owns padding on both sides. Every real byte
// is nonzero and differs from its neighbours, so a shift or a failed zero fill is visible.
fn s3e_copy_bytes(cuda: &cuda_ffi::Cuda, dir: &std::path::Path, disasm: &std::path::Path) {
    for (width, cache) in [(16, "cg"), (8, "ca")] {
        let body = format!("ld.param.u64 %rd1,[p0]; mov.u32 %r90,%laneid;
            mad.wide.u32 %rd2,%r90,64,%rd1; mov.u32 %r91,sm;
            mad.lo.u32 %r91,%r90,16,%r91; ld.global.u32 %r1,[%rd2];
            cp.async.{cache}.shared.global [%r91],[%rd2+16],{width},%r1;
            cp.async.commit_group; cp.async.wait_group 0;
            ld.shared.v2.b32 {{%r2,%r3}},[%r91]; st.global.v2.b32 [%rd2+32],{{%r2,%r3}};");
        let tail = if width == 16 {
            "ld.shared.v2.b32 {%r2,%r3},[%r91+8]; st.global.v2.b32 [%rd2+40],{%r2,%r3};"
        } else { "" };
        let ptx = kernel(&Case { name: "", decl: ".shared .align 16 .b8 sm[512];", params: ".param .u64 p0",
            body: format!("{body}\n{tail}") });
        let name = format!("copy_bytes_{width}");
        println!("==== {name} cuLink PTX ====\n{ptx}");
        let image = cuda.link_ptx_with_level(&ptx, Some(3)).unwrap();
        calibration_listing(dir, disasm, &name, &image);
        let mut bytes: Vec<_> = (0..32*64).map(|i| (1+i%251) as u8).collect();
        for (i, row) in bytes.chunks_exact_mut(64).enumerate() {
            row[..4].copy_from_slice(&((i%(width+1)) as u32).to_le_bytes());
        }
        let mut expected = bytes.clone();
        for (i, row) in expected.chunks_exact_mut(64).enumerate() {
            let n = i%(width+1);
            row.copy_within(16..16+n, 32);
            row[32+n..32+width].fill(0);
        }
        let k = cuda.load_cubin(&image, "kernel_main").unwrap();
        let buf = cuda.alloc(bytes.len()).unwrap();
        cuda.upload(buf, &bytes).unwrap();
        cuda.launch(&k, [1;3], [32,1,1], 0, &buf.to_le_bytes()).unwrap();
        cuda.download(buf, &mut bytes).unwrap();
        cuda.free(buf);
        cuda.unload(k);
        let wrong = bytes.iter().zip(&expected).filter(|(a,b)| a != b).count();
        println!("COPY_BYTES width={width} all_counts=0..={width} checked={} mismatches={wrong}", bytes.len());
        assert_eq!(wrong, 0, "HAND BACK: probe_ambiguous: {name}");
    }
}

fn s3e_forms(cuda: &cuda_ffi::Cuda, dir: &std::path::Path, disasm: &std::path::Path) {
    // At higher optimization levels the full mask can disappear at a converged PC.
    // Probe other constant masks and compiler levels without fabricating a WARPSYNC word.
    for level in [0, 3] {
        for (name, mask) in [("full", u32::MAX), ("low16", 0xffff), ("alternate", 0x5555_5555)] {
            let body = format!("{LANE_INPUT}
                shl.b32 %r10,1,%r90; and.b32 %r10,%r10,{mask}; setp.eq.u32 %p1,%r10,0;
                @%p1 bra L_end; mov.u32 %r91,sm; mad.lo.u32 %r91,%r90,4,%r91;
                st.volatile.shared.b32 [%r91],%r1; bar.warp.sync {mask};
                xor.b32 %r91,%r91,8; ld.volatile.shared.b32 %r2,[%r91]; st.global.b32 [%rd1+64],%r2; L_end:");
            let ptx = kernel(&Case { name: "", decl: ".shared .align 16 .b8 sm[128];", params: ".param .u64 p0", body });
            let name = format!("warpsync_{name}_O{level}");
            println!("==== {name} cuLink PTX ====\n{ptx}");
            let image = cuda.link_ptx_with_level(&ptx, Some(level)).unwrap();
            calibration_listing(dir, disasm, &name, &image);
        }
        // A lane-dependent parameter load varies descriptor allocation from the pressure
        // sweep. It also exposes pointer arithmetic for CAS where nvdisasm omits desc[].
        let body = "ld.param.u64 %rd1,[p0]; mov.u32 %r1,%tid.x; mad.wide.u32 %rd2,%r1,32,%rd1;
            ld.global.u32 %r2,[%rd2+8]; ld.global.u32 %r3,[%rd2+12];
            atom.global.add.u32 %r4,[%rd2],%r2; atom.global.cas.b32 %r5,[%rd2+16],%r2,%r3;
            st.global.v2.b32 [%rd2+24],{%r4,%r5};";
        let ptx = kernel(&Case { name: "", decl: "", params: ".param .u64 p0", body: body.into() });
        let name = format!("atomic_descriptor_O{level}");
        println!("==== {name} cuLink PTX ====\n{ptx}");
        let image = cuda.link_ptx_with_level(&ptx, Some(level)).unwrap();
        calibration_listing(dir, disasm, &name, &image);
    }
    // Let cuLink decide whether these source-level type combinations exist on this target.
    for op in ["min", "max"] {
        let body = format!("{LANE_INPUT} mov.u32 %r91,sm; atom.shared.{op}.f32 %f4,[%r91],%f1; st.global.f32 [%rd1+64],%f4;");
        let name = format!("atom_shared_{op}.f32");
        let ptx = kernel(&Case { name: "", decl: ".shared .align 4 .b8 sm[4];", params: ".param .u64 p0", body });
        println!("==== {name} cuLink PTX ====\n{ptx}");
        match cuda.link_ptx_with_level(&ptx, Some(3)) {
            Ok(image) => calibration_listing(dir, disasm, &name, &image),
            Err(error) => println!("LINK_REJECT {name} {error}"),
        }
    }
    s3e_copy_bytes(cuda, dir, disasm);
}

fn s3e_operands(cuda: &cuda_ffi::Cuda, dir: &std::path::Path, disasm: &std::path::Path) {
    // Keep masks simultaneously live across an intervening CTA barrier. This is a link
    // probe only: its PTX is never launched with arbitrary masks.
    let mut body = String::from(LANE_INPUT);
    for j in 0..16 {
        writeln!(body, "ld.volatile.global.b32 %r{},[%rd1+{}];", 10+j, 4*j).unwrap();
    }
    body.push_str("bar.sync 0;\n");
    for j in 0..16 {
        writeln!(body, "bar.warp.sync %r{}; st.volatile.global.b32 [%rd1+{}],%r{};", 10+j, 128+4*j, 10+j).unwrap();
    }
    let mut cases = vec![("warpsync_registers", body)];
    // Isolate independent address bit changes, including negative offsets. Do not infer the
    // signed range from a single +16 displacement; the driver can synthesize larger values.
    let mut body = String::from(LANE_INPUT);
    body.push_str("mov.u32 %r91,sm; mad.lo.u32 %r91,%r90,512,%r91; add.u32 %r91,%r91,%r1;\n");
    for off in [-2048,-256,-16,0,16,32,64,128,256,512,1024,2048,4096] {
        for (sm, gm) in [(off,0),(0,off)] {
            writeln!(body, "add.u32 %r92,%r91,{sm}; add.u64 %rd2,%rd1,{gm};
                cp.async.cg.shared.global [%r92], [%rd2],16;
                cp.async.commit_group; cp.async.wait_group 0;").unwrap();
        }
    }
    body.push_str("ld.volatile.shared.b32 %r1,[%r91]; st.volatile.global.b32 [%rd1+256],%r1;");
    cases.push(("async_displacements",body));
    for (name, body) in cases {
        let ptx = kernel(&Case { name: "", decl: ".shared .align 16 .b8 sm[16384];", params: ".param .u64 p0", body });
        println!("==== {name} cuLink PTX ====\n{ptx}");
        let image = cuda.link_ptx_with_level(&ptx, Some(3)).unwrap();
        calibration_listing(dir, disasm, name, &image);
    }
}

fn cbuf0_header_dump(cuda: &cuda_ffi::Cuda, dir: &std::path::Path, disasm: &std::path::Path) {
    use makepad_os_nv_sass::isa::{sm120::CBANK_MEM_DESC, sm120::CBANK_PARAMS, MemWidth, Opc, Src};
    use makepad_os_nv_sass::mir::{MInst, MNode, MirFunc, VRef};
    use makepad_os_nv_sass::{compile_mir, CompileOptions, SchedMode};
    use makepad_script::makepad_shader::shader_ir_compute::ComputeLayout;

    let mut m = MirFunc::default();
    let addr = VRef { v: m.vreg(2), c: 0 };
    let value = VRef { v: m.vreg(1), c: 0 };
    m.body.push(MNode::Inst(MInst::new(Opc::LdcuDesc { offset: CBANK_MEM_DESC })));
    let mut pointer = MInst::new(Opc::Ldc { offset: CBANK_PARAMS, wide: true });
    pointer.d = Some(addr);
    m.body.push(MNode::Inst(pointer));
    for i in 0..12 {
        let mut load = MInst::new(Opc::Ldc { offset: 0x350 + 4*i, wide: false });
        load.d = Some(value);
        let mut store = MInst::new(Opc::Stg { width: MemWidth::B32, offset: i32::from(4*i) });
        store.a = Some(addr);
        store.b = Src::Reg(value);
        m.body.extend([MNode::Inst(load), MNode::Inst(store)]);
    }
    let layout = ComputeLayout { push_size: 8, workgroup: [1; 3], ..Default::default() };
    let code = compile_mir(m, &layout, CompileOptions { sched_mode: SchedMode::Conservative, ..Default::default() }).unwrap();
    let image = code.to_cubin().unwrap();
    let path = dir.join("cbuf0_header_dump.cubin");
    std::fs::write(&path, &image).unwrap();
    println!("==== case cbuf0_header_dump ====");
    let mut words = String::new();
    dump(&mut words, &image).unwrap();
    print!("{words}");
    let listing = std::process::Command::new(disasm).args(["-hex", "-c"]).arg(path).output().unwrap();
    assert!(listing.status.success(), "{}", String::from_utf8_lossy(&listing.stderr));
    print!("{}", String::from_utf8_lossy(&listing.stdout));
    let k = cuda.load_cubin(&image, "kernel_main").unwrap();
    let buf = cuda.alloc(48).unwrap();
    cuda.upload(buf, &[0xa5; 48]).unwrap();
    cuda.launch(&k, [1; 3], [1; 3], 0, &buf.to_le_bytes()).unwrap();
    let mut bytes = [0; 48];
    cuda.download(buf, &mut bytes).unwrap();
    cuda.free(buf);
    cuda.unload(k);
    let values: Vec<_> = bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect();
    for (i, value) in values.iter().enumerate() {
        println!("c[0x0][{:#05x}] = {value:#010x}", 0x350 + 4*i);
    }
    assert_eq!(&values[4..7], &[1; 3], "launch block dimensions");
    assert_eq!(&values[8..11], &[1; 3], "launch grid dimensions");
}

// Fixed physical registers and issue order are essential here. The normal MIR scheduler
// would repair the very dependency being measured. All instruction forms and the control
// packer below are the existing ones. Only the marked experimental edges bypass a drain.
mod s3e_live {
    use super::{calibration_listing, cuda_ffi::Cuda};
    use makepad_os_nv_sass::cubin::{emit_cubin, KernelImage};
    use makepad_os_nv_sass::isa::{sm120::*, *};
    use std::path::Path;

    fn op(opc: Opc, d: u8, a: u8, b: Src<u8>, c: u8) -> PhysInst {
        let mut i = PhysInst::new(opc);
        i.d = (d != RZ).then_some(d);
        i.a = (a != RZ).then_some(a);
        i.b = b;
        i.c = (c != RZ).then_some(c);
        i
    }

    fn mov(d: u8, b: Src<u8>) -> PhysInst { op(Opc::Mov, d, RZ, b, RZ) }
    fn load(d: u8, width: MemWidth, offset: i32) -> PhysInst {
        op(Opc::Ldg { width, offset }, d, 2, Src::Zero, RZ)
    }
    fn output(src: u8, width: MemWidth, offset: i32) -> PhysInst {
        op(Opc::Stg { width, offset }, RZ, 8, Src::Reg(src), RZ)
    }
    fn gap(stall: u8) -> CtrlWord { CtrlWord { stall, yield_hint: false, ..Default::default() } }

    struct Program(Vec<SassWord>);
    impl Program {
        fn new() -> Self {
            let mut p = Self(Vec::new());
            p.safe(PhysInst::new(Opc::LdcuDesc { offset: CBANK_MEM_DESC }));
            for (reg, offset) in [(0, 0), (8, 8)] {
                p.safe(op(Opc::Ldc { offset: CBANK_PARAMS+offset, wide: true }, reg, RZ, Src::Zero, RZ));
            }
            p.safe(op(Opc::S2R(SpecialReg::LaneId), 10, RZ, Src::Zero, RZ));
            p.safe(op(Opc::S2R(SpecialReg::CtaIdX), 11, RZ, Src::Zero, RZ));
            p.safe(op(Opc::IMad { signed: false }, 12, 11, Src::Imm(32), 10));
            p.safe(op(Opc::IMadWide { signed: false }, 2, 12, Src::Imm(32), 0));
            p.safe(op(Opc::IMadWide { signed: false }, 8, 12, Src::Imm(32), 8));
            p.safe(op(Opc::S2R(SpecialReg::CgaCtaId), 14, RZ, Src::Zero, RZ));
            p.safe(op(Opc::IMad { signed: false }, 14, 14, Src::Imm(1 << 24), RZ));
            p.safe(op(Opc::IAdd3, 15, 14, Src::Imm(SHARED_RESERVED), RZ));
            p.safe(op(Opc::IMad { signed: false }, 13, 10, Src::Imm(16), 15));
            p
        }
        fn issue(&mut self, inst: PhysInst, ctrl: CtrlWord) {
            let isa = isa_for(SassArch::Sm120).unwrap();
            self.0.push(isa.encode_inst(&inst, self.0.len() as u32*16, &[]).unwrap().with_ctrl(ctrl));
        }
        fn safe(&mut self, inst: PhysInst) {
            let mut ctrl = gap(15);
            ctrl.wait_mask = 0x3f;
            if inst.opc.is_var_latency() { ctrl.wr_bar = 0; }
            if inst.opc.is_store() || matches!(inst.opc, Opc::Ldg { .. } | Opc::Ldsm { .. }) { ctrl.rd_bar = 1; }
            self.issue(inst, ctrl);
        }
        fn drain(&mut self) { self.safe(PhysInst::new(Opc::Nop)); }
        // Copy the driver's clock read verbatim. Save both registers in case its destination
        // is a pair. The empty-window sample includes the same saves, restores and reads.
        fn stamp(&mut self, clock: Option<(SassWord, u8)>, dest: u8) {
            let Some((word, reg)) = clock else { return };
            for j in 0..2 { self.safe(mov(163+j, Src::Reg(reg+j))); }
            self.0.push(word.with_ctrl(CtrlWord { stall: 15, wait_mask: 63, reuse: 0, ..word.ctrl() }));
            self.safe(mov(dest, Src::Reg(reg)));
            for j in 0..2 { self.safe(mov(reg+j, Src::Reg(163+j))); }
            if dest == 161 {
                self.safe(op(Opc::IAdd { wide: false, neg_a: false, neg_b: true }, 161, 161, Src::Reg(160), RZ));
                self.safe(output(161, MemWidth::B32, 16));
            }
        }
        fn spaced(&mut self, inst: PhysInst, cycles: u8) {
            assert!(cycles > 0);
            self.issue(inst, gap(cycles.min(15)));
            if cycles > 15 {
                for tail in (15..cycles).step_by(15) {
                    self.issue(PhysInst::new(Opc::Nop), gap((cycles-tail).min(15)));
                }
            }
        }
        fn image(mut self) -> Vec<u8> {
            let isa = isa_for(SassArch::Sm120).unwrap();
            let exit = self.0.len() as u32 * 16;
            self.safe(PhysInst::new(Opc::Exit));
            let mut words = self.0;
            words.push(isa.encode_self_bra(exit + 16).with_ctrl(gap(0)));
            while words.len() % 8 != 0 { words.push(isa.encode_nop(gap(0))); }
            let text: Vec<u8> = words.iter().flat_map(SassWord::to_bytes).collect();
            // Same register reservation across a spacing sweep, including the independent
            // HMMA train (32 four-word destinations starting at R32).
            emit_cubin(&KernelImage {
                name: "kernel_main", text: &text, reg_count: 168, param_cbank_offset: CBANK_PARAMS,
                param_size: 16, params: vec![(0, 8), (8, 8)], exit_offsets: &[exit], shared_bytes: 1024,
                reserved_shared: SHARED_RESERVED, barriers: 1, abi_version: isa.elf_abi_version(), elf_flags: isa.elf_flags(),
            }, Default::default())
        }
    }

    const CTAS: usize = 313; // 10,016 distinct lane records (one full warp per CTA).
    fn input(lane: usize, word: usize) -> u32 {
        (8*lane as u32 + word as u32).wrapping_mul(0x9e37_79b9) ^ 0x79a1_fc05
    }
    const POISON: u32 = 0xbada_55ed;

    struct Rig<'a> {
        cuda: &'a Cuda, dir: &'a Path, disasm: &'a Path, src: u64, dst: u64,
        clock: Option<(SassWord, u8)>,
    }
    impl Drop for Rig<'_> {
        fn drop(&mut self) { self.cuda.free(self.dst); self.cuda.free(self.src); }
    }
    impl Rig<'_> {
        fn run(&self, name: &str, p: Program, ctas: usize, timed: bool, expect: impl Fn(usize, usize) -> u32) -> bool {
            let image = p.image();
            println!("==== {name} live physical CUBIN ====");
            calibration_listing(self.dir, self.disasm, name, &image);
            let kernel = self.cuda.load_cubin(&image, "kernel_main").unwrap();
            let params: Vec<_> = [self.src, self.dst].into_iter().flat_map(u64::to_le_bytes).collect();
            let n = 32 * ctas;
            let mut bytes = POISON.to_le_bytes().repeat(8*n);
            self.cuda.upload(self.dst, &bytes).unwrap();
            let grid = [ctas as u32, 1, 1];
            self.cuda.launch(&kernel, grid, [32,1,1], 0, &params).unwrap_or_else(|e| panic!("{name}: {e}"));
            self.cuda.download(self.dst, &mut bytes).unwrap();
            let mut mismatches = 0;
            for (i, chunk) in bytes.chunks_exact(4).enumerate() {
                let got = u32::from_le_bytes(chunk.try_into().unwrap());
                if i%8 == 4 && self.clock.is_some() {
                    if i == 4 { println!("WARP_CYCLES {name} {got}"); }
                    assert_eq!(&bytes[16..20], chunk, "lanes must observe the same clock interval");
                    assert_ne!(got, POISON, "missing clock sample");
                    continue;
                }
                let wanted = if i%8 < 4 { expect(i/8, i%8) } else { POISON };
                if got != wanted {
                    if mismatches == 0 { println!("FIRST_MISMATCH {name} lane={} word={} got={got:08x} expected={wanted:08x}", i/8, i%8); }
                    mismatches += 1;
                }
            }
            if timed && mismatches == 0 {
                let ms = self.cuda.launch_timed_ms(&kernel, grid, [32,1,1], 0, &params).unwrap();
                println!("EVENT_MEDIAN {name} {ms:.6} ms");
            }
            if self.clock.is_some() && (timed || name == "empty_window" || name.starts_with("pred_wait_")) {
                let mut samples = vec![u32::from_le_bytes(bytes[16..20].try_into().unwrap())];
                for _ in 0..20 {
                    self.cuda.launch(&kernel, grid, [32,1,1], 0, &params).unwrap();
                    let mut delta = [0; 4];
                    self.cuda.download(self.dst + 16, &mut delta).unwrap();
                    samples.push(u32::from_le_bytes(delta));
                }
                samples.sort_unstable();
                println!("CLOCK_DISTRIBUTION {name} min={} median={} max={} launches={}", samples[0], samples[10], samples[20], samples.len());
            }
            if ctas > 1 {
                // Repeat the exact edge with only one resident warp. Interleaving other
                // warps in the grid can conceal a capture hazard at a short issue spacing.
                let parallel = bytes.clone();
                bytes.copy_from_slice(&POISON.to_le_bytes().repeat(8*n));
                self.cuda.upload(self.dst, &bytes).unwrap();
                for warp in 0..ctas {
                    let offset = (warp*32*32) as u64;
                    let args: Vec<_> = [self.src+offset, self.dst+offset].into_iter().flat_map(u64::to_le_bytes).collect();
                    self.cuda.launch(&kernel, [1;3], [32,1,1], 0, &args).unwrap();
                }
                self.cuda.download(self.dst, &mut bytes).unwrap();
                let mut serial_wrong = 0;
                for (i, chunk) in bytes.chunks_exact(4).enumerate() {
                    let wanted = if i%8 < 4 { expect(i/8, i%8) } else { POISON };
                    if chunk != wanted.to_le_bytes() { serial_wrong += 1; }
                }
                println!("SINGLE_WARP_SERIES {name} addresses={n} launches={ctas} mismatches={serial_wrong} same_as_grid={}", parallel == bytes);
                mismatches += serial_wrong;
            }
            self.cuda.unload(kernel);
            println!("READBACK {name} lanes={n} words={} mismatches={mismatches}", 4*n);
            mismatches == 0
        }
    }

    fn predicated(rig: &Rig) {
        for width in [MemWidth::B32, MemWidth::B128] {
            for active in [16, 0, 32] {
                let mut p = Program::new();
                p.safe(load(16, MemWidth::B128, 16)); // distinct old values in every component
                let mut cmp = op(Opc::ISetp { cmp: ICmp::Lt, signed: false, logic: PredLogic::And },
                    RZ, 10, Src::Imm(active), RZ);
                cmp.pd = Some(0);
                p.safe(cmp);
                for r in [2,3] {
                    let mut zero = mov(r, Src::Imm(0));
                    zero.guard = Some((0, true));
                    p.safe(zero);
                }
                p.drain();
                let mut ldg = load(16, width, 0);
                ldg.guard = Some((0, false));
                let (prefix, ctas) = if rig.clock.is_some() {
                    // This address pair stays live and stable. Time the write-barrier wait
                    // alone, before storing the destination. The empty window measures overhead.
                    p.stamp(rig.clock, 160);
                    p.issue(ldg, CtrlWord { wr_bar: 0, ..gap(1) });
                    p.issue(PhysInst::new(Opc::Nop), CtrlWord { wait_mask: 1, ..gap(1) });
                    p.stamp(rig.clock, 161);
                    p.safe(output(16, MemWidth::B128, 0));
                    ("pred_wait", 1)
                } else {
                    p.issue(ldg, CtrlWord { wr_bar: 0, rd_bar: 1, ..gap(1) });
                    p.issue(output(16, MemWidth::B128, 0), CtrlWord { wait_mask: 1, rd_bar: 2, ..gap(15) });
                    ("pred", CTAS)
                };
                let ok = rig.run(&format!("{prefix}_{width:?}_{active}"), p, ctas, false, |i,j| {
                    input(i, if i%32 < active as usize && j < width.regs() as usize { j } else { j+4 })
                });
                assert!(ok, "HAND BACK: probe_ambiguous");
            }
        }
    }

    fn read_capture(rig: &Rig, shared: bool, cycles: u8, protected: bool) -> bool {
        let mut p = Program::new();
        let src = if shared { 13 } else { 2 };
        let delta = if shared { 512 } else { 16 };
        p.safe(op(Opc::IAdd3, 14, src, Src::Imm(delta), RZ));
        if shared {
            // Two valid, differently tagged tiles. A late capture selects the wrong tile.
            for (offset, input_off) in [(0,0), (512,16)] {
                p.safe(load(16, MemWidth::B128, input_off));
                p.safe(op(Opc::Sts { width: MemWidth::B128, offset }, RZ, 13, Src::Reg(16), RZ));
            }
            p.safe(PhysInst::new(Opc::BarSync));
        }
        p.drain();
        let read = if shared {
            op(Opc::Ldsm { count: LdsmCount::X4, trans: false, offset: 0 }, 16, 13, Src::Zero, RZ)
        } else { load(16, MemWidth::B32, 0) };
        p.issue(read, CtrlWord { wr_bar: 0, rd_bar: if protected { 1 } else { SB_NONE }, ..gap(cycles) });
        p.issue(mov(src, Src::Reg(14)), CtrlWord { wait_mask: if protected { 2 } else { 0 }, ..gap(1) });
        let width = if shared { MemWidth::B128 } else { MemWidth::B32 };
        p.safe(output(16, width, 0));
        let name = if shared { "ldsm" } else { "ldg" };
        rig.run(&format!("capture_{name}_{cycles}_rd{protected}"), p, CTAS, false, |i,j| {
            if shared { input(i/32*32 + j*8 + i%32/4, i%4) }
            else if j == 0 { input(i, 0) } else { POISON }
        })
    }

    fn scoreboard_group(rig: &Rig, kind: &str, shared_sb: bool) -> bool {
        let mut p = Program::new();
        p.safe(load(16, MemWidth::B128, 16));
        p.drain();
        for j in 0..4 {
            let offset = i32::from(4*j);
            let inst = match kind {
                "ldg" => load(16+j, MemWidth::B32, offset),
                "stg" => output(16+j, MemWidth::B32, offset),
                "sts" => op(Opc::Sts { width: MemWidth::B32, offset }, RZ, 13, Src::Reg(16+j), RZ),
                _ => unreachable!(),
            };
            let ctrl = if kind == "ldg" {
                // Stable source address; each LDG gets its own read barrier.
                CtrlWord { wr_bar: if shared_sb { 0 } else { j }, rd_bar: if shared_sb { 1+j } else { SB_NONE }, ..gap(1) }
            } else {
                CtrlWord { rd_bar: if shared_sb { 5 } else { j }, ..gap(1) }
            };
            p.issue(inst, ctrl);
        }
        let wait_mask = if !shared_sb { 15 } else if kind == "ldg" { 1 } else { 32 };
        if kind == "ldg" {
            p.issue(output(16, MemWidth::B128, 0), CtrlWord { wait_mask, rd_bar: 5, ..gap(1) });
        } else {
            for j in 0..4 {
                p.issue(mov(16+j, Src::Imm(POISON)), CtrlWord { wait_mask: if j == 0 { wait_mask } else { 0 }, ..gap(1) });
            }
            if kind == "sts" {
                p.safe(PhysInst::new(Opc::BarSync));
                p.safe(op(Opc::Lds { width: MemWidth::B128, offset: 0 }, 20, 13, Src::Zero, RZ));
                p.safe(output(20, MemWidth::B128, 0));
            }
        }
        rig.run(&format!("group_{kind}_shared{shared_sb}"), p, CTAS, false, |i,j| {
            input(i, if kind == "ldg" { j } else { 4+j })
        })
    }

    fn alu(rig: &Rig, kind: Opc, cycles: u8) -> bool {
        let float = matches!(kind, Opc::FFma { .. } | Opc::FAdd { .. });
        let mut p = Program::new();
        for (reg, value) in [(16,2), (17,103), (18,3), (19,1)] {
            p.safe(mov(reg, Src::Imm(if float { (value as f32).to_bits() } else { value })));
        }
        let mut expected = 2u32;
        p.stamp(rig.clock, 160);
        for j in 0..32 {
            let src = 16+j%2;
            let c = if matches!(kind, Opc::FAdd { .. }) { RZ } else { 19 };
            p.spaced(op(kind, 33-src, src, Src::Reg(18), c), if j == 31 { 15 } else { cycles });
            expected = match kind {
                Opc::IAdd3 => expected.wrapping_add(4),
                Opc::IMad { .. } => expected.wrapping_mul(3).wrapping_add(1),
                Opc::FAdd { .. } => expected+3,
                Opc::FFma { .. } => 0, // separately evaluated below in f32
                _ => unreachable!(),
            };
        }
        p.stamp(rig.clock, 161);
        if matches!(kind, Opc::FFma { .. }) {
            expected = (0..32).fold(2.0f32, |v,_| v.mul_add(3.,1.)).to_bits();
        } else if float { expected = (expected as f32).to_bits(); }
        p.safe(output(16, MemWidth::B32, 0));
        let name = match kind { Opc::IAdd3 => "iadd3", Opc::IMad { .. } => "imad", Opc::FAdd { .. } => "fadd", _ => "ffma" };
        rig.run(&format!("{name}_{cycles}"), p, 1, false, |_,j| if j == 0 { expected } else { POISON })
    }

    fn tensor(rig: &Rig, name: &str, cycles: u8) -> bool {
        let mut p = Program::new();
        for r in 16..22 { p.safe(mov(r, Src::Imm(0x3c00_3c00))); }
        for r in 24..28 { p.safe(mov(r, Src::Imm(2.0f32.to_bits()))); }
        let hmma = |d| op(Opc::Hmma { kind: HmmaKind::F16 }, d, 16, Src::Reg(20), RZ);
        let mut expected = 16.0f32;
        match name {
            "pack_hmma" => {
                p.safe(mov(16, Src::Imm(0))); // stale input changes the first half tile
                p.safe(mov(22, Src::Imm(1.0f32.to_bits())));
                p.stamp(rig.clock, 160);
                p.spaced(op(Opc::F2Fp { kind: F16PackKind::F16x2 }, 16, 22, Src::Reg(22), RZ), cycles);
                p.spaced(hmma(24), 32);
                p.stamp(rig.clock, 161);
            }
            "hmma_fadd" => {
                p.stamp(rig.clock, 160);
                p.spaced(hmma(24), cycles);
                for r in 24..28 {
                    p.issue(op(Opc::FAdd { neg_a: false, neg_b: false, abs_a: false }, r, r, Src::Imm(1.0f32.to_bits()), RZ), gap(15));
                }
                p.stamp(rig.clock, 161);
                expected += 1.0;
            }
            "independent_hmma" => {
                // Consecutive pairs compute two independent 16x8 output fragments.
                // Cycle through 32 destinations so even at st=1 no WAW is closer than 32.
                p.stamp(rig.clock, 160);
                for j in 0..512 { p.spaced(hmma(32 + 4*(j%32) as u8), cycles); }
                p.stamp(rig.clock, 161);
                p.drain();
                p.drain();
                // Observe every destination; exact for 32 * 16.0 in binary32.
                for r in 24..28 { p.safe(mov(r, Src::Imm(0))); }
                for j in 0..32 {
                    for k in 0..4 {
                        p.safe(op(Opc::FAdd { neg_a: false, neg_b: false, abs_a: false }, 24+k, 24+k, Src::Reg(32+4*j+k), RZ));
                    }
                }
                expected *= 32.0;
            }
            _ => unreachable!(),
        }
        p.safe(output(24, MemWidth::B128, 0));
        rig.run(&format!("{name}_{cycles}"), p, 1, name == "independent_hmma", |_,_| expected.to_bits())
    }

    // Clock the two LDSM.X4 lane orders of a 16x16 half tile. Address
    // setup and tagged producer stores sit outside the clock window.
    fn banks(rig: &Rig) {
        for a in [true, false] {
            for swizzle in [false, true] {
                let mut p = Program::new();
                let and = |d, r, mask| op(Opc::Lop3 { lut: 0xc0 }, d, r, Src::Imm(mask), RZ);
                let flip = |p: &mut Program, r| {
                    if swizzle {
                        p.safe(and(23, r, 128));
                        p.safe(op(Opc::Shf(ShfKind::RightU32), 23, RZ, Src::Imm(3), 23));
                        p.safe(op(Opc::Lop3 { lut: 0x3c }, r, r, Src::Reg(23), RZ));
                    }
                };
                p.safe(load(16, MemWidth::B128, 0));
                flip(&mut p, 13);
                p.safe(op(Opc::Sts { width: MemWidth::B128, offset: 0 }, RZ, 13, Src::Reg(16), RZ));
                p.safe(PhysInst::new(Opc::BarSync));
                // A cycles through both groups of eight rows before changing
                // half. B cycles through both halves before changing rows.
                p.safe(and(20, 10, if a { 15 } else { 7 }));
                p.safe(and(21, 10, if a { 16 } else { 8 }));
                if !a {
                    p.safe(and(22, 10, 16));
                    p.safe(op(Opc::IMad { signed: false }, 22, 22, Src::Imm(16), RZ));
                    p.safe(op(Opc::IMad { signed: false }, 21, 21, Src::Imm(2), 22));
                }
                p.safe(op(Opc::IAdd3, 21, 21, Src::Reg(15), RZ));
                p.safe(op(Opc::IMad { signed: false }, 20, 20, Src::Imm(32), 21));
                flip(&mut p, 20);
                p.stamp(rig.clock, 160);
                for _ in 0..32 {
                    p.safe(op(Opc::Ldsm { count: LdsmCount::X4, trans: false, offset: 0 }, 24, 20, Src::Zero, RZ));
                }
                p.stamp(rig.clock, 161);
                p.safe(output(24, MemWidth::B128, 0));
                let name = format!("ldsm_{}_{}", if a { "a" } else { "b" }, if swizzle { "swizzle32" } else { "linear" });
                assert!(rig.run(&name, p, 1, true, |lane, word| {
                    let (group, half) = if a { (word % 2, word / 2) } else { (word / 2, word % 2) };
                    input(16 * group + 2 * (lane / 4) + half, lane % 4)
                }));
            }
        }
    }

    pub(super) enum Probe { All, PredicatedLoads, Scoreboards, Timing, Banks }
    pub(super) fn run(cuda: &Cuda, dir: &Path, disasm: &Path, probe: Probe) {
        let bytes: Vec<_> = (0..CTAS*32).flat_map(|lane| (0..8).flat_map(move |word| input(lane, word).to_le_bytes())).collect();
        let mut rig = Rig { cuda, dir, disasm, src: cuda.alloc(bytes.len()).unwrap(), dst: cuda.alloc(bytes.len()).unwrap(), clock: None };
        cuda.upload(rig.src, &bytes).unwrap();
        if matches!(probe, Probe::All | Probe::PredicatedLoads) { predicated(&rig); }
        if matches!(probe, Probe::PredicatedLoads) { return }
        if matches!(probe, Probe::Scoreboards) { return scoreboards(&rig) }
        let ptx = super::kernel(&super::Case { name: "", decl: "", params: ".param .u64 p0",
            body: "ld.param.u64 %rd1,[p0]; mov.u32 %r1,%clock; st.global.b32 [%rd1],%r1;".into() });
        println!("==== clock cuLink PTX ====\n{ptx}");
        let image = cuda.link_ptx_with_level(&ptx, Some(3)).unwrap();
        super::inspect_words(dir, disasm, "clock", &image, |word, asm| {
            if asm.contains(", SR_CLOCKLO ") {
                let (inst, operands) = asm.split_once(' ').unwrap();
                assert!(matches!(inst, "CS2R" | "CS2R.32" | "S2R"));
                let r = operands.strip_prefix('R').unwrap().split(',').next().unwrap().parse::<u8>().unwrap();
                assert!(r < 159 && rig.clock.replace((word, r)).is_none());
            }
        });
        assert!(rig.clock.is_some(), "no independently disassembled clock read");
        let mut empty = Program::new();
        empty.stamp(rig.clock, 160);
        empty.stamp(rig.clock, 161);
        assert!(rig.run("empty_window", empty, 1, false, |_,_| POISON));
        if matches!(probe, Probe::Banks) { return banks(&rig) }
        predicated(&rig);
        for kind in [Opc::IAdd3, Opc::IMad { signed: false }, Opc::FFma { neg: false },
            Opc::FAdd { neg_a: false, neg_b: false, abs_a: false }] {
            assert!(alu(&rig, kind, 15), "conservative ALU control");
            for st in 1..15 { alu(&rig, kind, st); }
        }
        for (name, spacings) in [("pack_hmma", (1..=15).collect::<Vec<_>>()), ("hmma_fadd", (1..=30).collect()),
            ("independent_hmma", vec![1,4,6,8,10,11])] {
            assert!(tensor(&rig, name, 32), "conservative tensor control");
            for st in spacings { tensor(&rig, name, st); }
        }
        if matches!(probe, Probe::All) {
            rig.clock = None;
            scoreboards(&rig);
        }
    }

    fn scoreboards(rig: &Rig) {
        let mut hazards = false;
        for (shared, cycles) in [(false, vec![1,2,4,6]), (true, (1..=6).collect())] {
            assert!(read_capture(rig, shared, 1, true), "protected address capture");
            for st in cycles { hazards |= !read_capture(rig, shared, st, false); }
        }
        for kind in ["stg", "sts", "ldg"] {
            assert!(scoreboard_group(rig, kind, false), "separate scoreboard control");
            hazards |= !scoreboard_group(rig, kind, true);
        }
        assert!(!hazards, "HAND BACK: rd_bar_hazard");
    }
}

// PTX ISA 8.7 §9.7.14.3 and §9.7.14.5. FP8 is also legal on the generic
// target. The K64 block-scaled forms require the architecture-specific target.
fn narrow_mma(cuda: &cuda_ffi::Cuda, dir: &std::path::Path, disasm: &std::path::Path) {
    use makepad_os_nv_sass::isa::{disasm::{decode, text}, isa_for, SassArch};
    let isa = isa_for(SassArch::Sm120).unwrap();
    for arch in ["sm_120", "sm_120a"] {
        for (name, spec, scales) in [
            ("e4m3", "m16n8k32.row.col.f32.e4m3.e4m3.f32", None),
            ("e5m2", "m16n8k32.row.col.f32.e5m2.e5m2.f32", None),
            ("e4m3_e5m2", "m16n8k32.row.col.f32.e4m3.e5m2.f32", None),
            ("e5m2_e4m3", "m16n8k32.row.col.f32.e5m2.e4m3.f32", None),
            ("ue4m3", "m16n8k64.row.col.kind::mxf4nvf4.block_scale.scale_vec::4X.f32.e2m1.e2m1.f32.ue4m3", Some(true)),
            ("ue8m0", "m16n8k64.row.col.kind::mxf4.block_scale.scale_vec::2X.f32.e2m1.e2m1.f32.ue8m0", Some(false)),
        ] {
            if scales.is_some() && arch == "sm_120" { continue }
            let case = mma_sweep(name, &format!("mma.sync.aligned.{spec}"), scales);
            let name = format!("{arch}_{name}");
            let ptx = kernel(&case).replacen("sm_120", arch, 1);
            println!("==== {name} ====");
            std::fs::write(dir.join(format!("{name}.ptx")), &ptx).unwrap();
            let image = cuda.link_ptx_with_level(&ptx, Some(3)).unwrap();
            let mut verified = 0;
            inspect_words(dir, disasm, &name, &image, |word, asm| {
                if !asm.contains(if scales.is_some() { "OMMA." } else { "QMMA." }) { return }
                // A scale reuse hint is outside the emitted subset. Do not mask
                // unknown bits to make an instruction round-trip.
                if scales.is_some() && (word.lo >> 48) & 15 != 0 {
                    assert!(decode(word, 0).is_err());
                    return;
                }
                let d = decode(word, 0).unwrap();
                assert_eq!(isa.encode_inst(&d.inst, 0, &[]).unwrap().with_ctrl(d.ctrl), word);
                assert_eq!(text(&d).split("//").next().unwrap().trim(), asm.trim_end_matches(';').trim().replace(".reuse", ""));
                verified += 1;
            });
            assert!(verified > 0, "{name} emitted no calibrated instructions");
            println!("{name} verified {verified} narrow instructions");
        }
    }
}

fn main() {
    let filter = std::env::args().nth(1);
    let out_dir = PathBuf::from(std::env::var("PROBE_OUT").unwrap_or_else(|_| "target/sm120_probe".into()));
    std::fs::create_dir_all(&out_dir).expect("create probe output directory");
    // Disassemble raw words without a CUDA context. The full tex_sm120 probe
    // below also links and loads the PTX cases on an sm_120 device.
    if filter.as_deref() == Some("tex_sm120_register") {
        return tex_register_forms(&out_dir, &common::cuda_tool("nvdisasm").expect("calibration requires nvdisasm"));
    }
    let Some(cuda) = cuda_ffi::cuda() else {
        eprintln!("sm120_probe: no CUDA device");
        std::process::exit(2);
    };
    println!("device: {} cc={}.{}", cuda.name, cuda.cc.0, cuda.cc.1);
    if cuda.cc != (12, 0) {
        eprintln!("sm120_probe: device is sm_{}{}, not sm_120: refusing to calibrate", cuda.cc.0, cuda.cc.1);
        std::process::exit(3);
    }
    if let Ok(expected) = std::env::var("NV_SASS_PROBE_DEVICE") {
        if cuda.name != expected {
            eprintln!("sm120_probe: device mismatch: expected {expected}, found {}", cuda.name);
            std::process::exit(3);
        }
    }
    let disasm = common::cuda_tool("nvdisasm");
    if filter.as_deref() == Some("narrow") {
        return narrow_mma(&cuda, &out_dir, disasm.as_deref().expect("calibration requires nvdisasm"));
    }
    if filter.as_deref() == Some("tex_sm120") {
        tex_register_forms(&out_dir, disasm.as_deref().expect("calibration requires nvdisasm"));
    }
    if filter.as_deref() == Some("s3e") {
        let d = disasm.as_deref().expect("calibration requires nvdisasm");
        assert!(s3e_isa(&cuda, &out_dir, d), "cuLink sweep incomplete");
        s3e_forms(&cuda, &out_dir, d);
        s3e_operands(&cuda, &out_dir, d);
        s3e_live::run(&cuda, &out_dir, d, s3e_live::Probe::All);
        return;
    }
    if filter.as_deref() == Some("s3e-operands") {
        s3e_operands(&cuda, &out_dir, disasm.as_deref().expect("calibration requires nvdisasm"));
        return;
    }
    if filter.as_deref() == Some("s3e-forms") {
        s3e_forms(&cuda, &out_dir, disasm.as_deref().expect("calibration requires nvdisasm"));
        return;
    }
    let live_probe = match filter.as_deref() {
        Some("s3e-live") => Some(s3e_live::Probe::All),
        Some("s3e-pred") => Some(s3e_live::Probe::PredicatedLoads),
        Some("s3e-scoreboards") => Some(s3e_live::Probe::Scoreboards),
        Some("banks") => Some(s3e_live::Probe::Banks),
        Some("s3e-timing") => Some(s3e_live::Probe::Timing),
        _ => None,
    };
    if let Some(probe) = live_probe {
        s3e_live::run(&cuda, &out_dir, disasm.as_deref().expect("calibration requires nvdisasm"), probe);
        return;
    }
    if filter.as_deref() == Some("s3e-isa") {
        if !s3e_isa(&cuda, &out_dir, disasm.as_deref().expect("calibration requires nvdisasm")) {
            std::process::exit(1);
        }
        return;
    }
    if let Some(name) = filter.as_deref().and_then(|f| f.strip_prefix("bisect:")) {
        bisect(&cuda, name);
        return;
    }
    if let Some(name) = filter.as_deref().and_then(|f| f.strip_prefix("isolate:")) {
        isolate(&cuda, name);
        return;
    }
    if filter.as_deref() == Some("emitter") {
        emitter(&cuda, &out_dir, disasm.as_deref());
        return;
    }
    if filter.as_deref().is_none_or(|f| matches!(f, "cbuf0_header_dump" | "s3c")) {
        cbuf0_header_dump(&cuda, &out_dir, disasm.as_deref().expect("calibration requires nvdisasm"));
    }
    let opt_level: Option<u32> = std::env::var("SM120_PROBE_OPT_LEVEL").ok().map(|s| s.parse().expect("integer JIT optimization level"));
    if let Some(level) = opt_level {
        println!("driver JIT optimization level: {level}");
    }
    let mut failed = 0;
    let baseline = cases().into_iter().map(|case| (case, false));
    let calibration = s3c_cases().into_iter().map(|case| (case, true));
    for (case, live) in baseline.chain(calibration) {
        if filter.as_deref().is_some_and(|f| !case.name.contains(f) && !(live && f == "s3c")) {
            continue;
        }
        let ptx = kernel(&case);
        println!("==== case {} ====", case.name);
        let cubin = match cuda.link_ptx_with_level(&ptx, opt_level) {
            Ok(c) => c,
            Err(e) => {
                println!("link failed: {e}\n{ptx}");
                failed += 1;
                continue;
            }
        };
        let path = out_dir.join(format!("{}.cubin", case.name));
        std::fs::write(&path, &cubin).expect("write cubin");
        let mut out = String::new();
        if let Err(e) = dump(&mut out, &cubin) {
            failed += 1;
            out.push_str(&format!("dump failed: {e}\n"));
        }
        print!("{out}");
        match cuda.load_cubin(&cubin, "kernel_main") {
            Ok(k) => {
                println!("load: ok regs={}", cuda.num_regs(&k).unwrap_or(-1));
                if live {
                    let bytes: Vec<_> = (0..32*256).flat_map(|i| (1.0f32 + (i % 7) as f32 * 0.125).to_le_bytes()).collect();
                    let buf = cuda.alloc(bytes.len()).unwrap();
                    cuda.upload(buf, &bytes).unwrap();
                    let result = cuda.launch(&k, [1; 3], [32, 1, 1], 0, &buf.to_le_bytes());
                    cuda.free(buf);
                    match result {
                        Ok(()) => println!("single warp launch: ok"),
                        Err(e) => { failed += 1; println!("single warp launch: {e}"); }
                    }
                }
                cuda.unload(k);
            }
            Err(e) => { failed += 1; println!("load: {e}"); }
        }
        if let Some(d) = &disasm {
            match std::process::Command::new(d).arg("-hex").arg("-c").arg(&path).output() {
                Ok(o) => {
                    println!("-- disassembly --");
                    print!("{}", String::from_utf8_lossy(&o.stdout));
                    if !o.status.success() {
                        failed += 1;
                        print!("{}", String::from_utf8_lossy(&o.stderr));
                    }
                }
                Err(e) => { failed += 1; println!("(disassembler failed: {e})"); }
            }
        } else if live {
            failed += 1;
            println!("missing nvdisasm");
        }
    }
    // the canary through the FFI: proves the driver path the live tests use
    if filter.is_none() {
        let ptx = kernel(&cases().remove(0));
        let cubin = cuda.link_ptx(&ptx).expect("link canary");
        let k = cuda.load_cubin(&cubin, "kernel_main").expect("load canary");
        let buf = cuda.alloc(4).expect("alloc");
        cuda.upload(buf, &[0; 4]).unwrap();
        cuda.launch(&k, [1, 1, 1], [1, 1, 1], 0, &buf.to_le_bytes()).expect("launch canary");
        let mut out = [0u8; 4];
        cuda.download(buf, &mut out).unwrap();
        println!("canary (driver cubin): {:#010x}", u32::from_le_bytes(out));
        cuda.free(buf);
        cuda.unload(k);
    }
    if failed > 0 {
        std::process::exit(1);
    }
}

/// Probe pass 2: which sections the driver needs in our image (each variant loaded and, when
/// it loads, run), our canary code inside the driver's own image, and NVIDIA's disassembler
/// over every compiled kernel (the encoder's cross-check).
fn emitter(cuda: &cuda_ffi::Cuda, out_dir: &std::path::Path, disasm: Option<&std::path::Path>) {
    use makepad_os_nv_sass::cubin::{tkinfo_note, CubinExtras};
    use makepad_os_nv_sass::{CompileOptions, SchedMode};
    let run = |name: &str, image: &[u8]| {
        let path = out_dir.join(format!("{name}.cubin"));
        std::fs::write(&path, image).unwrap();
        let loaded = match cuda.load_cubin(image, "kernel_main") {
            Ok(k) => {
                let buf = cuda.alloc(4).unwrap();
                cuda.upload(buf, &[0; 4]).unwrap();
                let r = cuda.launch(&k, [1, 1, 1], [1, 1, 1], 0, &buf.to_le_bytes());
                let mut out = [0u8; 4];
                cuda.download(buf, &mut out).ok();
                cuda.free(buf);
                cuda.unload(k);
                match r {
                    Ok(()) => format!("ran: {:#010x}", u32::from_le_bytes(out)),
                    Err(e) => format!("launch: {e}"),
                }
            }
            Err(e) => format!("load: {e}"),
        };
        println!("variant {name:<28} {loaded}");
        if let Some(d) = disasm {
            if let Ok(o) = std::process::Command::new(d).arg("-hex").arg("-c").arg(&path).output() {
                if !o.status.success() {
                    println!("  nvdisasm: {}", String::from_utf8_lossy(&o.stderr).trim());
                }
            }
        }
    };
    let ptx = kernel(&cases().remove(0));
    let driver = cuda.link_ptx(&ptx).expect("link canary");
    println!("driver canary image ({} bytes):\n{}", driver.len(), hex(&driver));
    run("driver", &driver);
    let elf = ElfView::parse(&driver).unwrap();
    let sec = |n: &str| elf.section(n).map(|s| elf.data(s).to_vec()).unwrap_or_default();
    let tk = Some(sec(".note.nv.tkinfo"));
    println!("driver .note.nv.cuinfo: {}", hex(&sec(".note.nv.cuinfo")));
    println!("our    .note.nv.cuinfo: {}", hex(&makepad_os_nv_sass::cubin::cuinfo_note(120)));

    let ours = common::canary(0x1337_BEEF, SchedMode::DependencyGraph).unwrap();
    println!("our canary:\n{}", makepad_os_nv_sass::isa::disasm::listing(&ours.words));
    let whole = Some(vec![(0u32, 8u32)]);
    let cg_rel = CubinExtras { callgraph: true, rel_action: true, ..Default::default() };
    for (name, extras, params) in [
        ("ours", CubinExtras::default(), None),
        ("ours_kparam8", CubinExtras::default(), whole.clone()),
        ("ours_callgraph_rel", cg_rel, None),
        ("ours_tkinfo_driver", CubinExtras { tkinfo: tk.clone(), ..Default::default() }, None),
        ("ours_tkinfo_first_record", CubinExtras { tkinfo: tk.as_ref().map(|t| t[..12 + 12 + u32::from_le_bytes(t[4..8].try_into().unwrap()) as usize].to_vec()), ..Default::default() }, None),
        ("ours_tkinfo_own", CubinExtras { tkinfo: Some(tkinfo_note("kernel_main", "makepad-os-nv-sass", "makepad-os-nv-sass 0.1", "", "")), ..Default::default() }, None),
        ("ours_tkinfo_empty_strings", CubinExtras { tkinfo: Some(tkinfo_note("", "", "", "", "")), ..Default::default() }, None),
        ("ours_tkinfo_own_cuda_release", CubinExtras { tkinfo: Some(tkinfo_note("kernel_main", "makepad-os-nv-sass", "Cuda compilation tools, release 13.3, V13.3.80", "", "")), ..Default::default() }, None),
        ("ours_tkinfo_section_empty", CubinExtras { tkinfo: Some(Vec::new()), ..Default::default() }, None),
        ("ours_tkinfo_driver_strings_kparam8", CubinExtras { tkinfo: tk.clone(), ..Default::default() }, whole.clone()),
    ] {
        run(name, &ours.to_cubin_with(extras, params).unwrap());
    }

    // our code in the driver's image (its exit record pointed at our EXIT)
    let mut t = driver.clone();
    let text = elf.section(".text.kernel_main").unwrap();
    let code = ours.code_bytes();
    let at = text.offset as usize;
    let n = code.len().min(text.size as usize);
    t[at..at + n].copy_from_slice(&code[..n]);
    let ki = elf.section(".nv.info.kernel_main").unwrap();
    let kd = &mut t[ki.offset as usize..(ki.offset + ki.size) as usize];
    if let Some(p) = kd.windows(4).position(|w| w == [4, 0x1c, 4, 0]) {
        kd[p + 4..p + 8].copy_from_slice(&ours.exit_offsets[0].to_le_bytes());
    }
    run("transplant_our_code", &t);

    // NVIDIA's disassembler over every kernel we compile (NV_SASS_PROBE_DISASM=1)
    let Some(d) = disasm.filter(|_| std::env::var_os("NV_SASS_PROBE_DISASM").is_some()) else { return };
    for k in common::all_kernels().unwrap() {
        for mode in [SchedMode::Conservative, SchedMode::DependencyGraph] {
            let s = k.sass(CompileOptions { sched_mode: mode, ..Default::default() }).unwrap();
            let path = out_dir.join(format!("{}_{mode:?}.cubin", k.name));
            std::fs::write(&path, s.to_cubin().unwrap()).unwrap();
            let o = std::process::Command::new(d).arg("-hex").arg("-c").arg(&path).output().unwrap();
            println!("==== nvdisasm {} {mode:?} ok={}", k.name, o.status.success());
            print!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
            println!("==== ours {} {mode:?}\n{}", k.name, makepad_os_nv_sass::isa::disasm::listing(&s.words));
        }
    }
}

/// One suspect instruction form in a kernel of its own (run one per process: an illegal
/// instruction poisons the context): loads word 0 (and the 16-byte vector at 0) of the buffer,
/// applies the form, stores the result at byte 32 (vectors at 48).
fn isolate(cuda: &cuda_ffi::Cuda, name: &str) {
    use makepad_os_nv_sass::isa::*;
    use makepad_os_nv_sass::mir::{MNode, MirFunc, VRef};
    use makepad_os_nv_sass::{compile_mir, CompileOptions, SchedMode};
    use makepad_script::makepad_shader::shader_ir_compute::ComputeLayout;
    let mut m = MirFunc::default();
    let mut body = Vec::new();
    let v = |m: &mut MirFunc, n: u8| VRef { v: m.vreg(n), c: 0 };
    let push = |body: &mut Vec<MNode>, opc: Opc, d: Option<VRef>, a: Option<VRef>, b: Src<VRef>, c: Option<VRef>| {
        let mut i: Inst<VRef, u32> = Inst::new(opc);
        (i.d, i.a, i.b, i.c) = (d, a, b, c);
        body.push(MNode::Inst(i));
    };
    let addr = v(&mut m, 2);
    let x = v(&mut m, 1);
    push(&mut body, Opc::LdcuDesc { offset: 0x358 }, None, None, Src::Zero, None);
    push(&mut body, Opc::Ldc { offset: 0x380, wide: true }, Some(addr), None, Src::Zero, None);
    push(&mut body, Opc::Ldg { width: MemWidth::B32, offset: 0 }, Some(x), Some(addr), Src::Zero, None);
    let d = v(&mut m, 1);
    let unary = |op: Opc| (op, Src::Reg(x));
    let (op, b) = match name {
        "mufu_ex2" => unary(Opc::Mufu(MufuFn::Ex2)),
        "mufu_rcp" => unary(Opc::Mufu(MufuFn::Rcp)),
        "mufu_rsq" => unary(Opc::Mufu(MufuFn::Rsq)),
        "frnd_floor" => unary(Opc::Frnd(Round::Floor)),
        "f2i_s32" => unary(Opc::F2I { signed: true, rnd: Round::Trunc }),
        "f2i_u32" => unary(Opc::F2I { signed: false, rnd: Round::Trunc }),
        "i2f_u32" => unary(Opc::I2F { signed: false }),
        "fadd_negneg" => (Opc::FAdd { neg_a: true, neg_b: true, abs_a: false }, Src::Zero),
        "fmnmx_min" => (Opc::FMnmx { max: false }, Src::Reg(x)),
        "fmul_imm" => (Opc::FMul { rz: false }, Src::Imm(0x3f00_0000)),
        "ldg_u8" | "ldg_s8" | "ldg_128" | "stg_u8" | "stg_128" | "fsetp_imm" => (Opc::Nop, Src::Zero),
        _ => panic!("unknown form {name}"),
    };
    let mut result = d;
    match name {
        "ldg_u8" | "ldg_s8" => {
            let w = if name == "ldg_u8" { MemWidth::U8 } else { MemWidth::S8 };
            push(&mut body, Opc::Ldg { width: w, offset: 1 }, Some(d), Some(addr), Src::Zero, None);
        }
        "stg_u8" => {
            push(&mut body, Opc::Stg { width: MemWidth::U8, offset: 33 }, None, Some(addr), Src::Reg(x), None);
            result = x;
        }
        "ldg_128" | "stg_128" => {
            let q = v(&mut m, 4);
            push(&mut body, Opc::Ldg { width: MemWidth::B128, offset: 0 }, Some(q), Some(addr), Src::Zero, None);
            push(&mut body, Opc::Stg { width: MemWidth::B128, offset: 48 }, None, Some(addr), Src::Reg(q), None);
            result = x;
        }
        "fsetp_imm" => {
            let p = m.pred();
            let mut i: Inst<VRef, u32> = Inst::new(Opc::FSetp { cmp: FCmp::Geu, logic: PredLogic::And, abs_a: false });
            (i.a, i.b, i.pd) = (Some(x), Src::Imm(0xc2fc_0000), Some(p));
            body.push(MNode::Inst(i));
            let mut sel: Inst<VRef, u32> = Inst::new(Opc::Sel);
            (sel.d, sel.b, sel.ps) = (Some(d), Src::Imm(1), Some((p, true)));
            body.push(MNode::Inst(sel));
        }
        _ => push(&mut body, op, Some(d), Some(x).filter(|_| !matches!(op, Opc::Mufu(_) | Opc::Frnd(_) | Opc::F2I { .. } | Opc::I2F { .. })), b, None),
    }
    if result == d || name.starts_with("ldg") {
        push(&mut body, Opc::Stg { width: MemWidth::B32, offset: 32 }, None, Some(addr), Src::Reg(d), None);
    } else if result == x {
        push(&mut body, Opc::Stg { width: MemWidth::B32, offset: 36 }, None, Some(addr), Src::Reg(x), None);
    }
    m.body = body;
    let layout = ComputeLayout { push_size: 8, workgroup: [1, 1, 1], ..Default::default() };
    let s = compile_mir(m, &layout, CompileOptions { sched_mode: SchedMode::Conservative, ..Default::default() }).unwrap();
    println!("isolate {name}:\n{}", makepad_os_nv_sass::isa::disasm::listing(&s.words));
    let k = cuda.load_cubin(&s.to_cubin().unwrap(), "kernel_main").unwrap();
    let buf = cuda.alloc(64).unwrap();
    let mut init = vec![0u8; 64];
    init[..4].copy_from_slice(&(-2.75f32).to_le_bytes());
    init[4..16].copy_from_slice(&[0x81, 0x82, 0x83, 0x84, 5, 6, 7, 8, 9, 10, 11, 12]);
    cuda.upload(buf, &init).unwrap();
    let r = cuda.launch(&k, [1, 1, 1], [1, 1, 1], 0, &buf.to_le_bytes());
    let mut out = vec![0u8; 64];
    let _ = cuda.download(buf, &mut out);
    match r {
        Ok(()) => println!("ISOLATE {name}: ok out[32..64] = {:02x?}", &out[32..64]),
        Err(e) => println!("ISOLATE {name}: {e}"),
    }
}

/// One statement-level cut of a failing kernel, compiled to SASS and run (one per process).
fn bisect(cuda: &cuda_ffi::Cuda, name: &str) {
    use makepad_os_nv_sass::{CompileOptions, SchedMode};
    let head = "workgroup_size: 64\n x: shader.buffer(f32)\n bytes: shader.buffer(u8)\n sbytes: shader.buffer(i8)\n words: shader.buffer(u32)\n v4: shader.buffer(vec4f)\n y: shader.buffer_rw(f32)\n out4: shader.buffer_rw(vec4f)\n outb: shader.buffer_rw(u8)\n outi: shader.buffer_rw(i32)\n n: shader.uniform(u32)\n";
    let body = match name {
        "exp" => "self.y[i] = exp(-self.x[i])",
        "div" => "let v = self.x[i]\n self.y[i] = v / (1.0 + v * v)",
        "rcp_exp" => "self.y[i] = 1.0 / (1.0 + exp(-self.x[i]))",
        "silu" => "let v = self.x[i]\n self.y[i] = v / (1.0 + exp(-v))",
        "out4_floor" => "let a = self.v4[i]\n self.out4[i] = vec4f(floor(a.x), a.y, a.z, a.w)",
        "out4_copy" => "self.out4[i] = self.v4[i]",
        "out4_bytes" => "let a = self.v4[i]\n self.out4[i] = vec4f(a.x * float(self.bytes[i]), min(a.y, float(self.sbytes[i])), a.z, a.w)",
        "outb" => "self.outb[i] = self.bytes[i] + u8(self.words[i] & u32(15))",
        "outi" => "let a = self.v4[i]\n self.outi[i] = i32(a.x * 3.0) + i32(u32(a.y * 7.0))",
        "f2i_s" => "self.outi[i] = i32(self.x[i] * 3.0)",
        "f2i_u" => "self.outi[i] = i32(u32(self.x[i] * 7.0))",
        "i2f_s8" => "self.y[i] = float(self.sbytes[i])",
        _ => panic!("unknown cut {name}"),
    };
    let src = format!("{{\n k: {{\n {head} main: fn() {{\n let i = global_id().x\n if i < self.n {{\n {body}\n }}\n }}\n }}\n}}");
    let k = common::compile_splash(&src, &["k"]).unwrap().remove(0);
    for mode in [SchedMode::Conservative, SchedMode::DependencyGraph] {
        let s = k.sass(CompileOptions { sched_mode: mode, ..Default::default() }).unwrap();
        let module = cuda.load_cubin(&s.to_cubin().unwrap(), "kernel_main").unwrap();
        let mut ptrs = Vec::new();
        let mut values: Vec<(String, u64)> = Vec::new();
        for slot in &s.layout.slots {
            if slot.size == 8 {
                let p = cuda.alloc(1 << 16).unwrap();
                let fill: Vec<u8> = (0..1u32 << 16).map(|j| (j * 37 % 251) as u8).collect();
                cuda.upload(p, &fill).unwrap();
                ptrs.push(p);
                values.push((slot.name.to_string(), p));
            } else {
                values.push((slot.name.to_string(), 64));
            }
        }
        let named: Vec<(&str, u64)> = values.iter().map(|(a, b)| (a.as_str(), *b)).collect();
        let r = cuda.launch(&module, [1, 1, 1], s.workgroup, 0, &common::pack_params(&s.layout, &named));
        match r {
            Ok(()) => println!("BISECT {name} {mode:?}: ok"),
            Err(e) => {
                println!("BISECT {name} {mode:?}: {e}\n{}", makepad_os_nv_sass::isa::disasm::listing(&s.words));
                return;
            }
        }
        for p in ptrs {
            cuda.free(p);
        }
        cuda.unload(module);
    }
}
