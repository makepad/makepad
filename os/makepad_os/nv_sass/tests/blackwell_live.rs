//! The live gate (Gate 4): every kernel compiled to SASS, wrapped in a CUBIN, loaded with
//! `cuModuleLoadData` (no PTX, no assembler) and run on an sm_120 GPU, against the existing PTX
//! backend's kernel on the same inputs, in both scheduling modes. Without a CUDA device (or on
//! another generation) each test says so and passes vacuously; `nv_sass_test.sh` requires the
//! device for the live gate.

mod common;

use common::cuda_ffi::{cuda, Cuda, Kernel};
use common::*;
use makepad_os_nv_sass::cubin::{text_of, ElfView};
use makepad_os_nv_sass::isa::disasm;
use makepad_os_nv_sass::lower::half_bits;
use makepad_os_nv_sass::{Cbuf0Writer, CompileOptions, CompiledSass, Opc, SassWord, SchedMode, Src};
use makepad_script::makepad_shader::shader_ir_compute::{ComputeLayout, ComputeSlotKind};
use makepad_script::LiveId;
use std::sync::MutexGuard;

const MODES: [SchedMode; 2] = [SchedMode::Conservative, SchedMode::DependencyGraph];

/// The device, when it is an sm_120 one. Another generation is a hand-back condition, not a
/// skip: the gate script requires the device.
fn device() -> Option<MutexGuard<'static, Cuda>> {
    let Some(cu) = cuda() else {
        assert!(std::env::var_os("NV_SASS_REQUIRE_DEVICE").is_none(), "NV_SASS_REQUIRE_DEVICE: no CUDA device");
        return None;
    };
    assert_eq!(cu.cc, (12, 0), "HAND BACK: the device ({}) is cc {}.{}, not sm_120", cu.name, cu.cc.0, cu.cc.1);
    Some(cu)
}

/// Deterministic inputs (xorshift64*).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    /// Uniform in [lo, hi).
    fn f32(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * ((self.next() >> 40) as f32 / (1u64 << 24) as f32)
    }
    fn u32(&mut self, below: u32) -> u32 {
        (self.next() >> 32) as u32 % below
    }
}

fn f32s(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}
fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}
fn as_f32(b: &[u8]) -> Vec<f32> {
    b.chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
}

/// One launch's inputs: the buffers by slot name (their initial contents, read back after the
/// launch) and the scalar params' bits.
struct Launch<'a> {
    grid: [u32; 3],
    bufs: Vec<(&'a str, Vec<u8>)>,
    scalars: Vec<(&'a str, u64)>,
}

fn run_kernel(
    cu: &Cuda,
    k: &Kernel,
    block: [u32; 3],
    shared: u32,
    params: &[u8],
    l: &Launch,
    ptrs: &[u64],
) -> Result<Vec<Vec<u8>>, String> {
    for ((_, init), &p) in l.bufs.iter().zip(ptrs) {
        cu.upload(p, init).map_err(|e| e.to_string())?;
    }
    cu.launch(k, l.grid, block, shared, params).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for ((_, init), &p) in l.bufs.iter().zip(ptrs) {
        let mut b = vec![0u8; init.len()];
        cu.download(p, &mut b).map_err(|e| e.to_string())?;
        out.push(b);
    }
    Ok(out)
}

/// Writes the parameter block through the Slice 3B ABI (`QmdKernelDesc` + `Cbuf0Writer`) and
/// checks it against the PTX layout's packing of the same values.
fn sass_params(s: &CompiledSass, ptx_layout: &ComputeLayout, values: &[(&str, u64)]) -> Vec<u8> {
    let desc = s.to_qmd_desc().unwrap();
    let mut w = Cbuf0Writer::new(&desc);
    w.write_grid_meta([1, 1, 1]).unwrap();
    let named: Vec<(LiveId, u64)> = values.iter().map(|(n, v)| (LiveId::from_str(n), *v)).collect();
    w.write_params(&s.layout, &named).unwrap();
    let block = w.param_block().to_vec();
    assert_eq!(block, pack_params(ptx_layout, values), "Cbuf0Writer and the PTX layout pack the parameter block differently");
    block
}

/// Writes our image and the driver's own for the same kernel side by side for a load failure
/// (error 200/209 is a hand-back with the ELF evidence).
fn load_failure(cu: &Cuda, name: &str, ours: &[u8], ptx: &str, err: String) -> String {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/nv_sass_live");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(format!("{name}.ours.cubin")), ours);
    let theirs = cu.link_ptx(ptx).unwrap_or_default();
    let _ = std::fs::write(dir.join(format!("{name}.driver.cubin")), &theirs);
    let mut s = format!("{name}: {err}\nimages in {}\n", dir.display());
    for (who, img) in [("ours", ours), ("driver", &theirs[..])] {
        match ElfView::parse(img) {
            Ok(v) => {
                for sec in &v.sections {
                    s += &format!("  {who} {:<28} type {:#x} flags {:#x} off {:#x} size {:#x} link {} info {:#x} align {}\n",
                        sec.name, sec.sh_type, sec.flags, sec.offset, sec.size, sec.link, sec.info, sec.align);
                }
            }
            Err(e) => s += &format!("  {who}: {e}\n"),
        }
    }
    let n = ours.len().min(theirs.len()).min(0x40);
    s += &format!("  ELF header ours   {:02x?}\n  ELF header driver {:02x?}\n", &ours[..n], &theirs[..n]);
    s
}

fn silicon_diagnostics(cu: &Cuda, k: &SplashKernel, ptx: &str) -> String {
    let dir = tool_dir("diagnostic");
    let mut report = String::new();
    if let Ok(image) = cu.link_ptx(ptx) {
        let path = dir.join("reference.cubin");
        if std::fs::write(&path, image).is_ok() {
            if let Ok(output) = std::process::Command::new("nvdisasm").args(["-hex", "-c"]).arg(path).output() {
                report.push_str(&format!("driver nvdisasm for {}\n{}",k.name,String::from_utf8_lossy(&output.stdout)));
            }
        }
    }
    for mode in MODES {
        if let Ok(code) = k.sass(CompileOptions { sched_mode: mode, ..Default::default() }) {
            report.push_str(&format!("{} {mode:?}\n{}", k.name, disasm::listing(&code.words)));
        }
    }
    let _ = std::fs::remove_dir_all(dir);
    report
}

fn archive_code(k: &SplashKernel, mode: SchedMode, s: &CompiledSass, image: &[u8]) {
    let Some(dir) = std::env::var_os("NV_SASS_PROOF_DIR") else { return };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{}.{mode:?}.cubin", k.name));
    std::fs::write(&path, image).unwrap();
    let output = std::process::Command::new("nvdisasm").args(["-hex", "-c"]).arg(&path).output().unwrap();
    assert!(output.status.success() && output.stderr.is_empty(), "{}", String::from_utf8_lossy(&output.stderr));
    let asm = String::from_utf8(output.stdout).unwrap();
    std::fs::write(path.with_extension("sass"), &asm).unwrap();
    let mut lines = asm.lines();
    let mut index = 0;
    while let Some(line) = lines.next() {
        let Some((address, text)) = line.trim_start().strip_prefix("/*").and_then(|l| l.split_once("*/")) else { continue };
        let pc = usize::from_str_radix(address, 16).unwrap();
        let hex = |l: &str| u64::from_str_radix(l.rsplit_once("/* 0x").unwrap().1.split_whitespace().next().unwrap(), 16).unwrap();
        let word = SassWord { lo: hex(line), hi: hex(lines.next().unwrap()) };
        assert_eq!((pc, word), (16 * index, s.words[index]));
        assert!(!text.contains("UNKNOWN") && !text.contains(".word"));
        let decoded = disasm::decode(word, pc as u32).unwrap();
        if matches!(
            decoded.inst.opc,
            Opc::Atomg { .. } | Opc::Atoms { .. } | Opc::Warpsync { .. } | Opc::Ldgsts { .. } | Opc::Ldgdepbar | Opc::Depbar { .. }
        ) {
            let listing = disasm::text(&decoded);
            let driver = text.split_once(';').expect("instruction terminator").0.trim();
            let ours = listing.split_once("//").unwrap().0.trim();
            assert_eq!(
                driver.split_whitespace().collect::<Vec<_>>(),
                ours.split_whitespace().collect::<Vec<_>>(),
                "{} {mode:?} pc={pc:#x}",
                k.name
            );
        }
        index += 1;
    }
    assert_eq!(index, s.words.len());
}

/// Runs the PTX oracle and both SASS scheduling modes on the same buffers.
fn differential(cu: &Cuda, k: &SplashKernel, l: &Launch) -> (Vec<Vec<u8>>, Vec<(SchedMode, Vec<Vec<u8>>)>) {
    let (ptx, ptx_layout) = k.ptx().unwrap();
    if let Some(dir) = std::env::var_os("NV_SASS_PROOF_DIR") {
        let dir = std::path::Path::new(&dir);
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{}.ptx", k.name)), &ptx).unwrap();
        let path = dir.join(format!("{}.driver.cubin", k.name));
        std::fs::write(&path, cu.link_ptx(&ptx).unwrap()).unwrap();
        save_disassembly(dir, &k.name, "driver", &std::fs::canonicalize(path).unwrap());
    }
    let timed = matches!(k.name.as_str(), "attention_d64" | "gated_delta_net_v4" | "gemv_q4k" | "gemv_q6k" | "attn_decode");
    let ptrs: Vec<u64> = l.bufs.iter().map(|(_, b)| cu.alloc(b.len()).unwrap()).collect();
    let mut values: Vec<(&str, u64)> = l.bufs.iter().zip(&ptrs).map(|((n, _), &p)| (*n, p)).collect();
    values.extend(l.scalars.iter().copied());

    let pk = cu.load_ptx(&ptx, "kernel_main").unwrap();
    let want = run_kernel(cu, &pk, ptx_layout.workgroup, ptx_layout.dynamic_shared_bytes, &pack_params(&ptx_layout, &values), l, &ptrs)
        .unwrap_or_else(|e| panic!("{} PTX oracle: {e}", k.name));
    if timed {
        let ms = cu
            .launch_timed_ms(&pk, l.grid, ptx_layout.workgroup, ptx_layout.dynamic_shared_bytes, &pack_params(&ptx_layout, &values))
            .unwrap();
        eprintln!("LIVE {} PTX {ms:.6} ms", k.name);
    }
    cu.unload(pk);

    let mut got = Vec::new();
    for mode in MODES {
        let s = k.sass(CompileOptions { sched_mode: mode, ..Default::default() }).unwrap();
        assert_eq!(s.workgroup, ptx_layout.workgroup);
        let params = sass_params(&s, &ptx_layout, &values);
        let image = s.to_cubin().unwrap();
        archive_code(k, mode, &s, &image);
        let sk = match cu.load_cubin(&image, "kernel_main") {
            Ok(sk) => sk,
            Err(e) if e.code == 200 || e.code == 209 => panic!("HAND BACK: {}\n{}", load_failure(cu, &k.name, &image, &ptx, e.to_string()), silicon_diagnostics(cu,k,&ptx)),
            Err(e) => panic!("{}", load_failure(cu, &k.name, &image, &ptx, e.to_string())),
        };
        assert_eq!(cu.num_regs(&sk).unwrap(), s.reg_count as i32, "{} {mode:?}: the driver's register count", k.name);
        let out = run_kernel(cu, &sk, s.workgroup, s.dynamic_shared_bytes, &params, l, &ptrs).unwrap_or_else(|e| {
            let hint = if e.contains("715") || e.contains("ILLEGAL_INSTRUCTION") { "HAND BACK: " } else { "" };
            panic!("{hint}{} {mode:?}: {e}\n{}", k.name, silicon_diagnostics(cu,k,&ptx))
        });
        if timed {
            let ms = cu.launch_timed_ms(&sk, l.grid, s.workgroup, s.dynamic_shared_bytes, &params).unwrap();
            eprintln!("LIVE {} {mode:?} {ms:.6} ms {} regs {} words", k.name, s.reg_count, s.words.len());
        }
        cu.unload(sk);
        got.push((mode, out));
    }
    for p in ptrs {
        cu.free(p);
    }
    (want, got)
}

/// Bit-exact comparison of every buffer.
fn assert_bits(name: &str, l: &Launch, want: &[Vec<u8>], got: &[(SchedMode, Vec<Vec<u8>>)]) {
    for (mode, out) in got {
        for (((buf, _), w), g) in l.bufs.iter().zip(want).zip(out) {
            if w != g {
                let at = w.iter().zip(g.iter()).position(|(a, b)| a != b).unwrap();
                let word = at / 4 * 4;
                let n = w.chunks(4).zip(g.chunks(4)).filter(|(a, b)| a != b).count();
                panic!("{name} {mode:?}: `{buf}` differs from PTX in {n} words, first at byte {at}: PTX {:02x?} SASS {:02x?}",
                    &w[word..(word + 4).min(w.len())], &g[word..(word + 4).min(g.len())]);
            }
        }
        eprintln!("{name} {mode:?}: bit-exact vs PTX");
    }
}

/// Largest absolute difference of an f32 buffer.
fn max_abs(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| if x.to_bits() == y.to_bits() { 0.0 } else { (x - y).abs() }).fold(0.0, |m: f32, d| if d.is_nan() { f32::INFINITY } else { m.max(d) })
}

fn assert_close(name: &str, buf: usize, want: &[Vec<u8>], got: &[(SchedMode, Vec<Vec<u8>>)], tol: f32) {
    let w = as_f32(&want[buf]);
    for (mode, out) in got {
        let err = max_abs(&w, &as_f32(&out[buf]));
        eprintln!("{name} {mode:?}: max abs err vs PTX {err:e}");
        assert!(err <= tol, "{name} {mode:?}: max abs err {err:e} vs PTX > {tol:e}");
    }
}

fn canary_run(cu: &Cuda, image: &[u8]) -> u32 {
    let k = cu.load_cubin(image, "kernel_main").unwrap_or_else(|e| {
        let ptx = ".version 8.7\n.target sm_120\n.address_size 64\n.visible .entry kernel_main(.param .u64 p0)\n{\n .reg .u64 %rd<4>;\n .reg .u32 %r<4>;\n ld.param.u64 %rd1, [p0];\n cvta.to.global.u64 %rd2, %rd1;\n mov.u32 %r1, 0x1337BEEF;\n st.global.u32 [%rd2], %r1;\n ret;\n}\n";
        let hb = if e.code == 200 || e.code == 209 { "HAND BACK: " } else { "" };
        panic!("{hb}{}", load_failure(cu, "canary", image, ptx, e.to_string()))
    });
    let p = cu.alloc(4).unwrap();
    cu.upload(p, &[0; 4]).unwrap();
    cu.launch(&k, [1, 1, 1], [1, 1, 1], 0, &p.to_le_bytes()).unwrap();
    let mut b = [0u8; 4];
    cu.download(p, &mut b).unwrap();
    cu.free(p);
    cu.unload(k);
    u32::from_le_bytes(b)
}

#[test]
fn blackwell_live_canary_store_constant() {
    let Some(cu) = device() else { return };
    for mode in MODES {
        let s = canary(0x1337_BEEF, mode).unwrap();
        let v = canary_run(&cu, &s.to_cubin().unwrap());
        assert_eq!(v, 0x1337_BEEF, "canary {mode:?}");
        eprintln!("canary {mode:?}: {v:#x}");
    }
}

#[test]
fn blackwell_live_vec_add_vs_ptx() {
    let Some(cu) = device() else { return };
    let all = all_kernels().unwrap();
    let n = 65_537u32;
    let mut r = Rng(0x5eed_0001);
    let a: Vec<f32> = (0..n).map(|_| r.f32(-1e3, 1e3)).collect();
    let b: Vec<f32> = (0..n).map(|_| r.f32(-1e3, 1e3)).collect();
    let l = Launch { grid: [n.div_ceil(256), 1, 1], bufs: vec![("a", f32s(&a)), ("b", f32s(&b)), ("c", vec![0xff; 4 * n as usize])], scalars: vec![("n", n as u64)] };
    let (want, got) = differential(&cu, kernel(&all, "vec_add"), &l);
    let c = as_f32(&want[2]);
    assert!((0..n as usize).all(|i| c[i].to_bits() == (a[i] + b[i]).to_bits()), "the PTX oracle itself is off");
    assert_bits("vec_add", &l, &want, &got);
}

#[test]
fn blackwell_live_fma_axpy_and_elementwise_scale_vs_ptx() {
    let Some(cu) = device() else { return };
    let all = all_kernels().unwrap();
    let n = 10_000u32;
    let mut r = Rng(0x5eed_0002);
    let x: Vec<f32> = (0..n).map(|_| r.f32(-50.0, 50.0)).collect();
    let y: Vec<f32> = (0..n).map(|_| r.f32(-50.0, 50.0)).collect();
    let l = Launch { grid: [n.div_ceil(128), 1, 1], bufs: vec![("x", f32s(&x)), ("y", f32s(&y))], scalars: vec![("n", n as u64), ("alpha", (-1.375f32).to_bits() as u64)] };
    let (want, got) = differential(&cu, kernel(&all, "fma_axpy"), &l);
    assert_bits("fma_axpy", &l, &want, &got);

    let l = Launch { grid: [n.div_ceil(256), 1, 1], bufs: vec![("src", f32s(&x)), ("dst", vec![0; 4 * n as usize])], scalars: vec![("n", (n - 3) as u64), ("scale", 0.3337f32.to_bits() as u64)] };
    let (want, got) = differential(&cu, kernel(&all, "scale"), &l);
    assert_bits("scale", &l, &want, &got);
}

#[test]
fn blackwell_live_branch_loop_and_add_row_bias_vs_ptx() {
    let Some(cu) = device() else { return };
    let all = all_kernels().unwrap();
    let n = 4099u32;
    let mut r = Rng(0x5eed_0003);
    let src: Vec<u32> = (0..n).map(|i| if i % 3 == 0 { r.u32(3000) } else { r.u32(u32::MAX) }).collect();
    let l = Launch { grid: [n.div_ceil(64), 1, 1], bufs: vec![("src", u32s(&src)), ("dst", vec![0; 4 * n as usize])], scalars: vec![("n", n as u64)] };
    let (want, got) = differential(&cu, kernel(&all, "branch_loop"), &l);
    assert_bits("branch_loop", &l, &want, &got);

    let (len, cols) = (10_007u32, 37u32);
    let dst: Vec<f32> = (0..len).map(|_| r.f32(-4.0, 4.0)).collect();
    let bias: Vec<f32> = (0..cols).map(|_| r.f32(-1.0, 1.0)).collect();
    let l = Launch { grid: [len.div_ceil(256), 1, 1], bufs: vec![("dst", f32s(&dst)), ("bias", f32s(&bias))], scalars: vec![("cols", cols as u64), ("len", len as u64)] };
    let (want, got) = differential(&cu, kernel(&all, "add_row_bias"), &l);
    assert_bits("add_row_bias", &l, &want, &got);
}

#[test]
fn blackwell_live_silu_transcendental_vs_ptx() {
    let Some(cu) = device() else { return };
    let all = all_kernels().unwrap();
    let n = 4096u32;
    let x: Vec<f32> = (0..n).map(|i| -80.0 + 160.0 * i as f32 / (n - 1) as f32).collect();
    let l = Launch { grid: [n.div_ceil(256), 1, 1], bufs: vec![("x", f32s(&x)), ("y", vec![0; 4 * n as usize])], scalars: vec![("n", n as u64)] };
    let (want, got) = differential(&cu, kernel(&all, "silu"), &l);
    assert_close("silu", 1, &want, &got, 1e-6);
    // against f64: 1e-6 absolute where |y| <= 1, relative beyond (an f32 ulp at 80 is 7.6e-6)
    for (mode, out) in &got {
        let y = as_f32(&out[1]);
        let worst = x.iter().zip(&y).map(|(&x, &y)| {
            let e = x as f64 / (1.0 + (-x as f64).exp());
            (y as f64 - e).abs() / e.abs().max(1.0)
        }).fold(0.0f64, f64::max);
        eprintln!("silu {mode:?}: max err vs f64 {worst:e} (relative past |y| = 1)");
        assert!(worst <= 1e-6, "silu {mode:?}: err vs f64 {worst:e}");
    }
}

#[test]
fn blackwell_live_row_sum_shared_bar_shfl_vs_ptx() {
    let Some(cu) = device() else { return };
    let all = all_kernels().unwrap();
    let rows = 16u32;
    let mut r = Rng(0x5eed_0004);
    for cols in [257u32, 1025] {
        let x: Vec<f32> = (0..rows * cols).map(|_| r.f32(-1.0, 1.0)).collect();
        let l = Launch { grid: [rows, 1, 1], bufs: vec![("x", f32s(&x)), ("y", vec![0; 4 * rows as usize])], scalars: vec![("cols", cols as u64)] };
        let (want, got) = differential(&cu, kernel(&all, "row_sum"), &l);
        assert_close(&format!("row_sum cols={cols}"), 1, &want, &got, 1e-5);
    }
}

#[test]
fn blackwell_live_llm_rms_norm_vs_ptx() {
    let Some(cu) = device() else { return };
    let all = all_kernels().unwrap();
    let mut r = Rng(0x5eed_0005);
    let (ne1, ne2, ne3) = (3u32, 2u32, 2u32);
    for ne0 in [257u32, 1024, 4096] {
        for (l2, w_mode) in [(0u32, 0u32), (0, 1), (1, 0), (1, 1)] {
            let (x_nb1, d_nb1) = (ne0 + 5, ne0 + 3);
            let (x_nb2, d_nb2) = (x_nb1 * ne1, d_nb1 * ne1);
            let (x_nb3, d_nb3) = (x_nb2 * ne2, d_nb2 * ne2);
            let x: Vec<f32> = (0..x_nb3 * ne3).map(|_| r.f32(-2.0, 2.0)).collect();
            let w: Vec<f32> = (0..ne0).map(|_| r.f32(0.5, 1.5)).collect();
            let l = Launch {
                grid: [ne1 * ne2 * ne3, 1, 1],
                bufs: vec![("x", f32s(&x)), ("dst", vec![0; 4 * (d_nb3 * ne3) as usize]), ("w", f32s(&w))],
                scalars: vec![
                    ("w_mode", w_mode as u64), ("ne0", ne0 as u64), ("ne1", ne1 as u64), ("ne2", ne2 as u64),
                    ("x_nb1", x_nb1 as u64), ("x_nb2", x_nb2 as u64), ("x_nb3", x_nb3 as u64),
                    ("d_nb1", d_nb1 as u64), ("d_nb2", d_nb2 as u64), ("d_nb3", d_nb3 as u64),
                    ("eps", 1e-6f32.to_bits() as u64), ("l2", l2 as u64),
                ],
            };
            let (want, got) = differential(&cu, kernel(&all, "norm"), &l);
            assert_close(&format!("norm ne0={ne0} l2={l2} w_mode={w_mode}"), 1, &want, &got, 1e-5);
        }
    }
}

#[test]
fn blackwell_live_multi_width_mem_vec4_vs_ptx() {
    let Some(cu) = device() else { return };
    let all = all_kernels().unwrap();
    let n = 1000u32;
    let mut r = Rng(0x5eed_0006);
    let bytes: Vec<u8> = (0..n).map(|_| r.u32(256) as u8).collect();
    let sbytes: Vec<u8> = (0..n).map(|_| r.u32(256) as u8).collect();
    let words: Vec<u32> = (0..n).map(|_| r.u32(u32::MAX)).collect();
    let v4: Vec<f32> = (0..4 * n).map(|_| r.f32(-300.0, 300.0)).collect();
    let l = Launch {
        grid: [n.div_ceil(64), 1, 1],
        bufs: vec![
            ("bytes", bytes), ("sbytes", sbytes), ("words", u32s(&words)), ("v4", f32s(&v4)),
            ("out4", vec![0; 16 * n as usize]), ("outb", vec![0; n as usize]), ("outi", vec![0; 4 * n as usize]),
        ],
        scalars: vec![("n", (n - 1) as u64)],
    };
    let (want, got) = differential(&cu, kernel(&all, "multi_width"), &l);
    assert_bits("multi_width", &l, &want, &got);
}

#[test]
fn blackwell_live_negative_control_proves_raw_sass_execution() {
    let Some(cu) = device() else { return };
    let s = canary(0x1337_BEEF, SchedMode::DependencyGraph).unwrap();
    let image = s.to_cubin().unwrap();
    assert_eq!(&image[..4], b"\x7fELF");
    assert_eq!(u16::from_le_bytes([image[18], image[19]]), makepad_os_nv_sass::cubin::EM_CUDA);
    let (at, text) = text_of(&image, "kernel_main").unwrap();
    // the one MOV of the immediate, found by decoding the image's own code
    let words: Vec<SassWord> = text.chunks(16).map(|c| SassWord::from_bytes(c)).collect();
    let idx = words.iter().enumerate().position(|(i, w)| {
        disasm::decode(*w, 16 * i as u32).map(|d| d.inst.opc == Opc::Mov && d.inst.b == Src::Imm(0x1337_BEEF)).unwrap_or(false)
    }).expect("the canary's MOV 0x1337beef");
    let delta = 0x0100_0010u32;
    let mut patched = image.clone();
    let imm = at + 16 * idx + 4; // lo[63:32]
    let v = u32::from_le_bytes(patched[imm..imm + 4].try_into().unwrap());
    patched[imm..imm + 4].copy_from_slice(&(v + delta).to_le_bytes());
    let (base, moved) = (canary_run(&cu, &image), canary_run(&cu, &patched));
    eprintln!("negative control: {base:#x} -> {moved:#x}");
    assert_eq!(base, 0x1337_BEEF);
    assert_eq!(moved, 0x1337_BEEF + delta, "the patched immediate in .text must reach the output");
}

/// The parameter-block slots are the PTX layout's, so the SASS and PTX launches agree.
#[test]
fn live_layout_matches_ptx_slots() {
    for k in all_kernels().unwrap().into_iter().chain(s3c_kernels().unwrap()) {
        let (_, pl) = k.ptx().unwrap();
        let s = k.sass(CompileOptions::default()).unwrap();
        let a: Vec<_> = s.layout.slots.iter().map(|x| (x.name, x.offset, x.size, matches!(x.kind, ComputeSlotKind::Buffer { .. }))).collect();
        let b: Vec<_> = pl.slots.iter().map(|x| (x.name, x.offset, x.size, matches!(x.kind, ComputeSlotKind::Buffer { .. }))).collect();
        assert_eq!(a, b, "{}", k.name);
        assert_eq!(s.param_size, pl.push_size, "{}", k.name);
    }
}

struct Case {
    launch: Launch<'static>,
    // The destination is the final buffer. Keep the CPU reference in f64 through comparison.
    expected: Vec<f64>,
}

fn samples(len: usize, seed: u64) -> Vec<f32> {
    let mut r = Rng(seed);
    (0..len).map(|_| r.f32(-0.75, 0.75)).collect()
}

fn rows_case(masked: bool, rows: u32, cols: u32) -> Case {
    let x = samples((rows * cols) as usize, 0x68ab);
    let stride = u64::from(cols / 4);
    let mut bufs = vec![("x", f32s(&x))];
    let mut scalars = vec![("x_s1", stride), ("x_s2", stride * u64::from(rows)), ("d_s1", stride), ("d_s2", stride * u64::from(rows))];
    let mut expected = Vec::with_capacity(x.len());
    if masked {
        let scale = 0.75f32;
        let mut mask = samples(x.len(), 0x927c);
        mask[..cols as usize].fill(f32::NEG_INFINITY);
        for (r, mask) in x.chunks_exact(cols as usize).zip(mask.chunks_exact(cols as usize)) {
            let vals: Vec<_> = r.iter().zip(mask).map(|(&x, &m)| f64::from(x) * f64::from(scale) + f64::from(m)).collect();
            let peak = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            if peak.is_finite() {
                let sum: f64 = vals.iter().map(|x| (x - peak).exp()).sum();
                expected.extend(vals.iter().map(|x| (x - peak).exp() / sum));
            } else {
                expected.resize(expected.len() + r.len(), 0.0);
            }
        }
        bufs.push(("mask", f32s(&mask)));
        scalars.extend([
            ("ncols", u64::from(cols)),
            ("mask_s1", stride),
            ("mask_s2", stride * u64::from(rows)),
            ("mask_ne1", u64::from(rows)),
            ("mask_ne2", 1),
            ("scale", u64::from(scale.to_bits())),
        ]);
    } else {
        let eps = 1e-5f32;
        for r in x.chunks_exact(cols as usize) {
            let rms = (r.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / f64::from(cols) + f64::from(eps)).sqrt();
            expected.extend(r.iter().map(|&x| f64::from(x) / rms));
        }
        scalars.extend([
            ("ne0", u64::from(cols)),
            ("x_s3", stride * u64::from(rows)),
            ("d_s3", stride * u64::from(rows)),
            ("eps", u64::from(eps.to_bits())),
        ]);
    }
    bufs.push(("dst", vec![0xff; 4 * x.len()]));
    Case { launch: Launch { grid: [rows, 1, 1], bufs, scalars }, expected }
}

fn glu_case(n4: u32) -> Case {
    let a = samples(n4 as usize * 4, 193);
    let b = samples(a.len(), 527);
    let expected = a.iter().zip(&b).map(|(&a, &b)| f64::from(a) * f64::from(b) / (1.0 + (-f64::from(a)).exp())).collect();
    Case {
        launch: Launch {
            grid: [n4.div_ceil(256).min(256), 1, 1],
            bufs: vec![("a", f32s(&a)), ("b", f32s(&b)), ("dst", vec![0xff; 4 * a.len()])],
            scalars: vec![("n4", n4.into())],
        },
        expected,
    }
}

fn rope_case(heads: u32, tokens: u32, imrope: bool, ext: bool) -> Case {
    let dim = 128usize;
    let pos: Vec<u32> = (0..4 * tokens).map(|i| (i * 7 + 3) % 23).collect();
    let x = samples(heads as usize * tokens as usize * dim, 739);
    let mut expected = vec![0.0; x.len()];
    let scale = 0.75f32;
    let attn = 1.125f32;
    let sections = [5usize, 8, 7, 4];
    for token in 0..tokens as usize {
        for head in 0..heads as usize {
            let base = (token * heads as usize + head) * dim;
            for j in 0..64 {
                let s = j % 24;
                let stream = if imrope {
                    let i = s % 3;
                    if s < 3 * sections[i] {
                        i
                    } else {
                        3
                    }
                } else if s < 5 {
                    0
                } else if s < 13 {
                    1
                } else if s < 20 {
                    2
                } else {
                    3
                };
                let original = f64::from(pos[token + stream * tokens as usize]) * 10000f64.powf(-((2 * j) as f64) / 128.0);
                let ramp = if ext { 1.0 - ((j as f64 - 4.0) / 28.0).clamp(0.0, 1.0) } else { 0.0 };
                let theta = original * (f64::from(scale) * (1.0 - ramp) + ramp);
                let mscale = f64::from(attn) * if ext { 1.0 + 0.1 * (1.0 / f64::from(scale)).ln() } else { 1.0 };
                let (sin, cos) = theta.sin_cos();
                let (a, b) = (f64::from(x[base + j]), f64::from(x[base + 64 + j]));
                expected[base + j] = (a * cos - b * sin) * mscale;
                expected[base + 64 + j] = (a * sin + b * cos) * mscale;
            }
        }
    }
    let mut scalars = vec![
        ("ne0", 128),
        ("ne2", tokens.into()),
        ("imrope", u64::from(imrope)),
        ("n_dims", 128),
        ("sect_0", 5),
        ("sect_1", 8),
        ("sect_2", 7),
        ("sect_3", 4),
    ];
    for (name, value) in [
        ("freq_base", 10000.0),
        ("freq_scale", scale),
        ("ext_factor", if ext { 1.0 } else { 0.0 }),
        ("attn_factor", attn),
        ("corr0", 4.0),
        ("corr1", 32.0),
    ] {
        scalars.push((name, u64::from(value.to_bits())));
    }
    for (name, s) in [
        ("s_nb0", 1),
        ("d_nb0", 1),
        ("s_nb1", 128),
        ("d_nb1", 128),
        ("s_nb2", 128 * heads),
        ("d_nb2", 128 * heads),
        ("s_nb3", 128 * heads * tokens),
        ("d_nb3", 128 * heads * tokens),
    ] {
        scalars.push((name, s.into()));
    }
    Case {
        launch: Launch {
            grid: [heads, tokens, 1],
            bufs: vec![("src", f32s(&x)), ("pos", u32s(&pos)), ("dst", vec![0xff; 4 * x.len()])],
            scalars,
        },
        expected,
    }
}

fn quant_case(n: usize, k: usize, m: usize) -> Case {
    use makepad_os_nv_sass::lower::{half_bits, half_float};
    let mut rng = Rng(0x7284);
    let mut w = Vec::new();
    let mut xs = Vec::new();
    let x: Vec<u8> = (0..k * m).map(|_| rng.u32(256) as u8).collect();
    for _ in 0..k * m / 32 {
        xs.push((1 + rng.u32(7)) as f32 / 512.0);
        xs.push(0.0);
    }
    let mut expected = vec![0f64; n * m];
    for row in 0..n {
        for unit in 0..k / 256 {
            let ds: [u16; 8] = std::array::from_fn(|_| half_bits((1 + rng.u32(7)) as f32 / 256.0));
            for d in ds {
                w.extend(d.to_le_bytes());
            }
            for (p, &d) in ds.iter().enumerate() {
                let weights: [i8; 32] = std::array::from_fn(|_| rng.u32(256) as u8 as i8);
                w.extend(weights.iter().map(|&q| q as u8));
                for col in 0..m {
                    let base = col * k + unit * 256 + p * 32;
                    let dot: i32 = weights.iter().zip(&x[base..]).map(|(&a, &b)| i32::from(a) * (i32::from(b) - 128)).sum();
                    expected[col * n + row] += f64::from(dot) * f64::from(half_float(d)) * f64::from(xs[base / 32 * 2]);
                }
            }
        }
    }
    Case {
        launch: Launch {
            grid: [n.div_ceil(8) as u32, 1, 1],
            bufs: vec![("w4", w), ("xq4", x), ("xs", f32s(&xs)), ("dst", vec![0xff; 4 * n * m])],
            scalars: vec![("k", k as u64), ("n", n as u64), ("m", m as u64), ("w_row", (k / 256 * 272) as u64), ("d_col", n as u64)],
        },
        expected,
    }
}

fn bf16_mv_case(n: usize, k: usize) -> Case {
    use makepad_shader::shader_ir::bf16_bits;
    let x = samples(k, 642);
    let w = samples(n * k, 753);
    let bits: Vec<_> = w.into_iter().map(bf16_bits).collect();
    let bf = |v: u16| f64::from(f32::from_bits(u32::from(v) << 16));
    let expected = bits.chunks_exact(k).map(|row| row.iter().zip(&x).map(|(&w, &x)| bf(w) * bf(bf16_bits(x))).sum()).collect();
    Case {
        launch: Launch {
            grid: [n as u32, 1, 1],
            bufs: vec![("w4", bits.into_iter().flat_map(u16::to_le_bytes).collect()), ("x", f32s(&x)), ("dst", vec![0xff; 4 * n])],
            scalars: vec![("k", k as u64)],
        },
        expected,
    }
}

fn gemm_case(name: &str, n: usize, m: usize, k: usize) -> Case {
    use makepad_os_nv_sass::lower::{half_bits, half_float};
    use makepad_shader::shader_ir::bf16_bits;
    let bf = name.starts_with("bf16");
    let shared = name == "gemm_shared";
    let x = samples(m * k, 876);
    let w = samples(n * k, 567);
    let round = |v: f32| if bf { f32::from_bits(u32::from(bf16_bits(v)) << 16) } else { half_float(half_bits(v)) };
    let wbuf = if bf { f32s(&w) } else { w.iter().flat_map(|&v| half_bits(v).to_le_bytes()).collect() };
    let xr: Vec<_> = x.iter().map(|&v| f64::from(round(v))).collect();
    let mut expected = vec![0.0; n * m];
    for (d, row) in expected.chunks_exact_mut(m).zip(w.chunks_exact(k)) {
        for (&a, b) in row.iter().zip(xr.chunks_exact(m)) {
            let a = f64::from(round(a));
            for (dst, &b) in d.iter_mut().zip(b) {
                *dst += a * b;
            }
        }
    }
    let tile = if bf {
        16
    } else if shared {
        32
    } else {
        64
    };
    let (wn, xn) = if shared || bf { ("w", "x") } else { ("w4", "x4") };
    Case {
        launch: Launch {
            grid: [n.div_ceil(tile) as u32, m.div_ceil(tile) as u32, 1],
            bufs: vec![(wn, wbuf), (xn, f32s(&x)), ("dst", vec![0xff; 4 * n * m])],
            scalars: vec![("n", n as u64), ("m", m as u64), ("k", k as u64)],
        },
        expected,
    }
}

fn check_case(cu: &Cuda, k: &SplashKernel, case: Case, ptx_tol: f32, cpu_tol: f64) {
    let (want, got) = differential(cu, k, &case.launch);
    let dst = want.len() - 1;
    let oracle = as_f32(&want[dst]);
    let errs: Vec<_> = got.iter().map(|(_, output)| max_abs(&oracle, &as_f32(&output[dst]))).collect();
    if errs[0] <= ptx_tol && errs[1] > ptx_tol {
        panic!("HAND BACK: {} Conservative error {}, DependencyGraph error {}\n{}", k.name, errs[0], errs[1], silicon_diagnostics(cu,k,&k.ptx().unwrap().0));
    }
    assert_close(&k.name, dst, &want, &got, ptx_tol);
    for (mode, outputs) in got {
        let actual = as_f32(&outputs[dst]);
        assert_eq!(actual.len(), case.expected.len());
        let mut worst = 0f64;
        for (j, (&a, &b)) in actual.iter().zip(&case.expected).enumerate() {
            let err = (f64::from(a) - b).abs();
            assert!(err <= cpu_tol, "{} {mode:?} output[{j}]={a}, f64={b}, error={err}", k.name);
            worst = worst.max(err);
        }
        eprintln!("{} {mode:?} max_abs vs f64={worst:e}", k.name);
    }
}

fn one(src: &str, name: &str) -> SplashKernel {
    compile_splash(src, &[name]).unwrap().remove(0)
}

#[test]
fn blackwell_live_s3c_norm_v4_vs_ptx() {
    let Some(cu) = device() else { return };
    let k = one(LLM, "norm_v4");
    for cols in [256, 1024, 4096] {
        check_case(&cu, &k, rows_case(false, 32, cols), 1e-5, 1e-5);
    }
}
#[test]
fn blackwell_live_s3c_softmax_mask_v4_vs_ptx() {
    let Some(cu) = device() else { return };
    let k = one(LLM, "softmax_mask_v4");
    for cols in [256, 1024, 4096] {
        check_case(&cu, &k, rows_case(true, 16, cols), 1e-5, 1e-5);
    }
}
#[test]
fn blackwell_live_s3c_swiglu_v4_vs_ptx() {
    let Some(cu) = device() else { return };
    check_case(&cu, &one(LLM, "glu_v4"), glu_case(65536), 1e-6, 1e-6);
}
#[test]
fn blackwell_live_s3c_rope_multi_vs_ptx() {
    let Some(cu) = device() else { return };
    let k = one(LLM, "rope_multi");
    for imrope in [false, true] {
        for ext in [false, true] {
            check_case(&cu, &k, rope_case(4, 8, imrope, ext), 1e-5, 1e-5);
        }
    }
}
#[test]
fn blackwell_live_s3c_gemv_q80_vs_ptx() {
    let Some(cu) = device() else { return };
    let k = one(LLM, "gemv_q80");
    for m in [1, 2] {
        check_case(&cu, &k, quant_case(512, 1024, m), 1e-4, 1e-4);
    }
}
#[test]
fn blackwell_live_s3c_bf16_matvec_vs_ptx() {
    let Some(cu) = device() else { return };
    check_case(&cu, &one(BF16_KERNELS, "bf16_matvec"), bf16_mv_case(512, 1024), 1e-4, 1e-4);
}
#[test]
fn blackwell_live_s3c_gemm_shared_f16_vs_ptx() {
    let Some(cu) = device() else { return };
    let k = one(GEMM, "gemm_shared");
    for (n, m, d) in [(256, 256, 256), (99, 131, 96)] {
        check_case(&cu, &k, gemm_case(&k.name, n, m, d), 1e-3, 1e-3);
    }
}
#[test]
fn blackwell_live_s3c_tensor_core_hmma_f16_gemm_vs_ptx() {
    let Some(cu) = device() else { return };
    let k = one(GEMM, "gemm_coop_16x16x16");
    for (n, m, d) in [(512, 512, 512), (197, 132, 96)] {
        check_case(&cu, &k, gemm_case(&k.name, n, m, d), 1e-3, 1e-3);
    }
}
#[test]
fn blackwell_live_s3c_tensor_core_hmma_bf16_gemm_vs_ptx() {
    let Some(cu) = device() else { return };
    let k = one(BF16_KERNELS, "bf16_gemm_coop_16x16x16");
    for (n, m, d) in [(512, 512, 512), (99, 131, 96)] {
        check_case(&cu, &k, gemm_case(&k.name, n, m, d), 1e-4, 1e-2);
    }
}

fn tool_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("nv_sass_{name}_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    dir
}

#[test]
fn blackwell_live_s3c_nvdisasm_agreement_and_negative_control() {
    use makepad_os_nv_sass::isa::{isa_for, IdpSign, SassArch};
    let Some(cu) = device() else { return };
    let dir = tool_dir("disasm");
    let mut total = [0; 5];
    for k in s3c_kernels().unwrap() {
        for mode in MODES {
            let s = k.sass(CompileOptions { sched_mode: mode, ..Default::default() }).unwrap();
            let path = dir.join("kernel.cubin");
            std::fs::write(&path, s.to_cubin().unwrap()).unwrap();
            let output = std::process::Command::new("nvdisasm").args(["-hex", "-c"]).arg(path).output().unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && !text.contains("UNKNOWN") && !text.contains(".word") && output.stderr.is_empty(),
                "{} {mode:?}: {}",
                k.name,
                String::from_utf8_lossy(&output.stderr)
            );
            let hex = |line: &str| {
                let (_, tail) = line.rsplit_once("/* 0x").expect("nvdisasm word");
                u64::from_str_radix(tail.split_whitespace().next().unwrap(), 16).unwrap()
            };
            let mut lines = text.lines();
            let mut index = 0;
            while let Some(line) = lines.next() {
                let Some((address, asm)) = line.trim_start().strip_prefix("/*").and_then(|s| s.split_once("*/")) else { continue };
                let pc = usize::from_str_radix(address, 16).expect("nvdisasm PC");
                assert_eq!(pc, 16 * index, "{} {mode:?}: disassembly address", k.name);
                let word = SassWord { lo: hex(line), hi: hex(lines.next().expect("high word")) };
                assert_eq!(word, s.words[index], "{} {mode:?} at {pc:#x}", k.name);
                let decoded = disasm::decode(word, pc as u32).unwrap();
                index += 1;
                let group = match decoded.inst.opc {
                    Opc::F2F16 { .. } => 0, Opc::F2Fp { .. } => 1, Opc::Hmma { .. } => 2,
                    Opc::Ldsm { .. } => 3, Opc::Idp4a { .. } => 4, _ => continue,
                };
                let listing = disasm::text(&decoded);
                let mnemonic = |w: &&str| !w.starts_with('@');
                assert_eq!(asm.split_whitespace().find(mnemonic), listing.split_whitespace().find(mnemonic), "{} {mode:?} at {pc:#x}", k.name);
                total[group] += 1;
            }
            assert_eq!(index, s.words.len(), "{} {mode:?}: incomplete disassembly",k.name);
        }
    }
    assert!(total.iter().all(|&n| n > 0));
    std::fs::remove_dir_all(dir).unwrap();
    let src = r#"{ probe: {
        workgroup_size: 1
        dst: shader.buffer_rw(u32)
        main: fn() {
            let a = self.dst[0] + u32(16909060)
            self.dst[0] = dot4_u8(a,u32(2172748161))
        }
    } }"#;
    let k = one(src, "probe");
    for sched_mode in MODES {
        let s = k.sass(CompileOptions { sched_mode, ..Default::default() }).unwrap();
        let image = s.to_cubin().unwrap();
        let at = text_of(&image, "kernel_main").unwrap().0;
        let (pc, mut decoded) = s
            .words
            .iter()
            .enumerate()
            .find_map(|(idx, &w)| {
                let d = disasm::decode(w, 16 * idx as u32).unwrap();
                matches!(d.inst.opc, Opc::Idp4a { sign: IdpSign::U8U8 }).then_some((idx, d))
            })
            .unwrap();
        decoded.inst.opc = Opc::Idp4a { sign: IdpSign::U8S8 };
        let word = isa_for(SassArch::Sm120).unwrap().encode_inst(&decoded.inst, 16 * pc as u32, &[]).unwrap().with_ctrl(decoded.ctrl);
        let mut patched = image.clone();
        patched[at + 16 * pc..at + 16 * (pc + 1)].copy_from_slice(&word.to_bytes());
        assert_eq!(canary_run(&cu, &image), 10 * 129);
        assert_eq!(canary_run(&cu, &patched), (-1270i32) as u32);
    }
}

fn save_disassembly(dir: &std::path::Path, kernel: &str, variant: &str, path: &std::path::Path) {
    let Some(proof) = std::env::var_os("NV_SASS_PROOF_DIR") else { return };
    let output = std::process::Command::new("nvdisasm").args(["-hex", "-c"]).arg(path).current_dir(dir).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    std::fs::write(std::path::Path::new(&proof).join(format!("{kernel}.{variant}.sass")), output.stdout).unwrap();
}

fn benchmark(cu: &Cuda, dir: &std::path::Path, k: SplashKernel, case: Case, amount: f64, unit: &str, tolerance: f64) -> Option<String> {
    let mut miss = None;
    let l = &case.launch;
    let (ptx, layout) = k.ptx().unwrap();
    let src = dir.join("kernel.ptx");
    let obj = dir.join("kernel.cubin");
    std::fs::write(&src, ptx).unwrap();
    let tool = std::process::Command::new("ptxas").args(["-arch=sm_120", "-O3", "-o"]).arg(&obj).arg(src).output().unwrap();
    assert!(tool.status.success(), "{}", String::from_utf8_lossy(&tool.stderr));
    save_disassembly(dir, &k.name, "ptxas", &obj);
    let pk = cu.load_cubin(&std::fs::read(&obj).unwrap(), "kernel_main").unwrap();
    let ptrs: Vec<_> = l.bufs.iter().map(|(_, b)| cu.alloc(b.len()).unwrap()).collect();
    let mut values: Vec<_> = l.bufs.iter().zip(&ptrs).map(|((n, _), &p)| (*n, p)).collect();
    values.extend_from_slice(&l.scalars);
    let params = pack_params(&layout, &values);
    // Transfers and reference checks sit outside the CUDA-event measurement.
    let verify = |image: &Kernel, block, shared, params: &[u8]| {
        for ((_, b), &p) in l.bufs.iter().zip(&ptrs) {
            cu.upload(p, b).unwrap();
        }
        cu.launch(image, l.grid, block, shared, params).unwrap();
        let mut dst = vec![0; case.expected.len() * 4];
        cu.download(*ptrs.last().unwrap(), &mut dst).unwrap();
        for (i, (b, &want)) in dst.chunks_exact(4).zip(&case.expected).enumerate() {
            let got = f32::from_le_bytes(b.try_into().unwrap());
            assert!((f64::from(got) - want).abs() <= tolerance, "{} bench output {i}: {got} vs {want}", k.name);
        }
    };
    verify(&pk, layout.workgroup, layout.dynamic_shared_bytes, &params);
    let oracle = cu.launch_timed_ms(&pk, l.grid, layout.workgroup, layout.dynamic_shared_bytes, &params).unwrap();
    let regs = cu.num_regs(&pk).unwrap();
    cu.unload(pk);
    for mode in MODES {
        let s = k.sass(CompileOptions { sched_mode: mode, ..Default::default() }).unwrap();
        let image = s.to_cubin().unwrap();
        if std::env::var_os("NV_SASS_PROOF_DIR").is_some() {
            std::fs::write(&obj, &image).unwrap();
            save_disassembly(dir, &k.name, &format!("{mode:?}"), &obj);
        }
        let sk = cu.load_cubin(&image, "kernel_main").unwrap();
        let params = sass_params(&s, &layout, &values);
        verify(&sk, s.workgroup, s.dynamic_shared_bytes, &params);
        let t = cu.launch_timed_ms(&sk, l.grid, s.workgroup, s.dynamic_shared_bytes, &params).unwrap();
        let rate = amount / (f64::from(t) * if unit == "TFLOP/s" { 1e9 } else { 1e6 });
        println!(
            "BENCH | {} | {mode:?} | {t:.6} | {oracle:.6} | {:.3} | {rate:.3} {unit} | {} | {regs} | {}",
            k.name,
            t / oracle,
            s.reg_count,
            s.words.len()
        );
        if mode == SchedMode::DependencyGraph {
            let (limit, min_rate, max_regs) = match k.name.as_str() {
                "gemm_coop_16x16x16" => (1.50, 20.0, 64),
                "bf16_gemm_coop_16x16x16" => (1.25, 0.0, 34),
                "rope_multi" => (1.25, 0.0, 40),
                "gemv_q80" => (1.10, 2300.0, 40),
                _ => (1.15, 0.0, 255),
            };
            let ratio = t / oracle;
            if !(ratio > 0.0 && ratio <= limit && rate >= min_rate && s.reg_count <= max_regs) {
                miss = Some(format!(
                    "{}: ratio={ratio:.6} limit={limit}, {rate:.3} {unit} minimum={min_rate}, {} regs maximum={max_regs}",
                    k.name, s.reg_count
                ));
            }
        }
        cu.unload(sk);
    }
    for p in ptrs {
        cu.free(p);
    }
    miss
}

#[test]
fn blackwell_live_s3c_bench_sass_vs_ptxas() {
    let Some(cu) = device() else { return };
    let dir = tool_dir("bench");
    println!("BENCH | kernel | schedule | sass_ms | ptxas_ms | ratio | throughput | sass_regs | ptxas_regs | sass_words");
    let mut misses = Vec::new();
    let mut run = |k: SplashKernel, case: Case, tol: f64| {
        let bytes = case.launch.bufs.iter().map(|(_, b)| b.len()).sum::<usize>() as f64;
        misses.extend(benchmark(&cu, &dir, k, case, bytes, "GB/s", tol));
    };
    let n = 1 << 24usize;
    {
        let a = samples(n, 467);
        let b = samples(n, 865);
        let expected = a.iter().zip(&b).map(|(&a, &b)| f64::from(a) + f64::from(b)).collect();
        let bufs = vec![("a", f32s(&a)), ("b", f32s(&b)), ("c", vec![0xff; 4 * n])];
        run(
            one(TEST_KERNELS, "vec_add"),
            Case { launch: Launch { grid: [(n / 256) as u32, 1, 1], bufs, scalars: vec![("n", n as u64)] }, expected },
            1e-6,
        );
    }
    run(one(LLM, "norm_v4"), rows_case(false, 4096, 4096), 1e-5);
    run(one(LLM, "softmax_mask_v4"), rows_case(true, 2048, 4096), 1e-5);
    run(one(LLM, "glu_v4"), glu_case((n / 4) as u32), 1e-6);
    run(one(LLM, "rope_multi"), rope_case(32, 512, true, true), 1e-5);
    run(one(LLM, "gemv_q80"), quant_case(4096, 4096, 1), 1e-4);
    for (src, name, tol) in [(GEMM, "gemm_coop_16x16x16", 1e-3), (BF16_KERNELS, "bf16_gemm_coop_16x16x16", 1e-2)] {
        misses.extend(benchmark(&cu, &dir, one(src, name), gemm_case(name, 1024, 1024, 1024), 2.0 * 1024f64.powi(3), "TFLOP/s", tol));
    }
    std::fs::remove_dir_all(dir).unwrap();
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

#[test]
fn blackwell_live_s3e_async_copy() {
    let Some(cu) = device() else { return };
    for (width, ty) in [(16, "vec4u"), (8, "vec2u")] {
        // One CTA per source size, so the oracle checks every byte, including the zero tail.
        for constant_size in (0..=width).map(Some).chain([None]) {
            let size = constant_size.map_or_else(|| "group_id().x".to_owned(), |n| format!("u32({n})"));
            let src = format!(
                "{{ copy: {{ workgroup_size: 32
                src: shader.buffer({ty}) dst: shader.buffer_rw({ty}) sm: shader.workgroup({ty},32)
                main: fn() {{
                    let lane=local_index()
                    let i=global_id().x
                    async_copy_{width}(self.sm[lane],self.src[i],{size})
                    async_commit()
                    async_wait(1)
                    async_wait_all()
                    barrier()
                    self.dst[i]=self.sm[lane]
                }}
            }} }}"
            );
            let mut k = one(&src, "copy");
            let variant = constant_size.map_or_else(|| "dynamic".to_owned(), |n| n.to_string());
            k.name = format!("async_copy_{width}_{variant}");
            let groups = width + 1;
            let data: Vec<_> = (0..groups * 32 * width).map(|i| (i % 251 + 1) as u8).collect();
            let l = Launch { grid: [groups, 1, 1], bufs: vec![("src", data.clone()), ("dst", vec![0xef; data.len()])], scalars: vec![] };
            let (want, got) = differential(&cu, &k, &l);
            for (i, &byte) in want[1].iter().enumerate() {
                let n = constant_size.map_or_else(|| i / (32 * width as usize), |n| n as usize);
                assert_eq!(byte, if i % (width as usize) < n { data[i] } else { 0 }, "copy {width} {size} at {i}");
            }
            assert_bits("async_copy", &l, &want, &got);
        }
    }
}

#[test]
fn blackwell_live_s3e_atomics() {
    let Some(cu) = device() else { return };
    let k = one(
        r#"{ add: {workgroup_size: 128
        dst: shader.buffer_rw(f32) sm: shader.workgroup(f32,1)
        main: fn() {
            if local_index()==0 { self.sm[0]=0.0 }
            barrier()
            let old=atomic_add(self.sm[0],1.0)
            self.dst[1+global_id().x]=old
            barrier()
            if local_index()==0 { atomic_add(self.dst[0],self.sm[0]) }
        }
    }}"#,
        "add",
    );
    let l = Launch { grid: [4, 1, 1], bufs: vec![("dst", vec![0; 4 * (1 + 4 * 128)])], scalars: vec![] };
    let (want, got) = differential(&cu, &k, &l);
    for out in std::iter::once(&want).chain(got.iter().map(|(_, b)| b)) {
        let v = as_f32(&out[0]);
        assert_eq!(v[0], 512.0);
        for block in v[1..].chunks_exact(128) {
            let mut actual = block.to_vec();
            actual.sort_by(f32::total_cmp);
            assert!(actual.iter().enumerate().all(|(lane, &old)| old == lane as f32));
        }
    }
    let k = one(
        r#"{ rmw: { workgroup_size: 32
        dst: shader.buffer_rw(u32) sm: shader.workgroup(u32,32)
        main: fn() {
            let t=local_index()
            let a=global_id().x*8
            self.sm[t]=t+2
            self.dst[a+1]=atomic_cas(self.sm[t],t+2,t+3)
            self.dst[a+2]=atomic_min(self.sm[t],t)
            self.dst[a+3]=atomic_max(self.sm[t],t+5)
            self.dst[a+4]=atomic_exch(self.dst[a],self.sm[t])
            self.dst[a+5]=atomic_cas(self.dst[a],t+5,t+7)
            self.dst[a+6]=atomic_min(self.dst[a],t)
            self.dst[a+7]=atomic_max(self.dst[a],t+8)
        }
    }}"#,
        "rmw",
    );
    let l = Launch { grid: [2, 1, 1], bufs: vec![("dst", vec![0; 64 * 8 * 4])], scalars: vec![] };
    let (want, got) = differential(&cu, &k, &l);
    assert_bits("atomics", &l, &want, &got);

    let k = one(
        r#"{ signed_rmw: { workgroup_size: 32
        dst: shader.buffer_rw(i32) sm: shader.workgroup(i32,32)
        main: fn() {
            let t=local_index()
            let a=t*8
            self.sm[t]=i32(0)
            self.dst[a+1]=atomic_add(self.sm[t],i32(5))
            self.dst[a+2]=atomic_min(self.sm[t],i32(-3))
            self.dst[a+3]=atomic_max(self.sm[t],i32(2))
            self.dst[a+4]=self.sm[t]
            self.dst[a+5]=atomic_add(self.dst[a],i32(5))
            self.dst[a+6]=atomic_min(self.dst[a],i32(-3))
            self.dst[a+7]=atomic_max(self.dst[a],i32(2))
        }
    }}"#,
        "signed_rmw",
    );
    let l = Launch { grid: [1, 1, 1], bufs: vec![("dst", vec![0; 32 * 8 * 4])], scalars: vec![] };
    let (want, got) = differential(&cu, &k, &l);
    // Both locations end at 2; their three atomics return 0, 5 and -3.
    let expected = [2_i32, 0, 5, -3, 2, 0, 5, -3].map(i32::to_le_bytes).concat();
    for (lane, words) in want[0].chunks_exact(expected.len()).enumerate() {
        assert_eq!(words, expected, "signed atomic results for lane {lane}");
    }
    assert_bits("signed_rmw", &l, &want, &got);
}

#[test]
fn blackwell_live_s3e_warpsync() {
    let Some(cu) = device() else { return };
    let k = one(
        r#"{ warp: {workgroup_size: 32
        dst: shader.buffer_rw(u32) sm: shader.workgroup(u32,32)
        main: fn() {
            let lane=local_index()
            if lane>=7 {
                self.sm[lane]=lane+32
                subgroup_barrier()
                self.dst[lane]=self.sm[7+(lane-6)%25]+subgroup_first(lane)
            }
        }
    }}"#,
        "warp",
    );
    let l = Launch { grid: [1, 1, 1], bufs: vec![("dst", vec![0xff; 128])], scalars: vec![] };
    let (want, got) = differential(&cu, &k, &l);
    let expected: Vec<_> = (0..32).map(|i| if i < 7 { u32::MAX } else { 46 + (i - 6) % 25 }).collect();
    assert_eq!(want[0], u32s(&expected));
    assert_bits("divergent warp", &l, &want, &got);
}

#[test]
fn blackwell_live_s3e_pred_ldg() {
    let Some(cu) = device() else { return };
    for (ty, words) in [("u32", 1), ("vec4u", 4)] {
        let src = format!(
            "{{ pred: {{ workgroup_size: 32
            src: shader.buffer({ty}) dst: shader.buffer_rw({ty}) n: shader.uniform(u32)
            main: fn() {{
                let t=local_index()
                var v={ty}(113)
                if t<self.n {{ v=self.src[t] }}
                self.dst[t]=v
            }}
        }} }}"
        );
        let mut k = one(&src, "pred");
        k.name = format!("pred_ldg_{ty}");
        let s = k.sass(Default::default()).unwrap();
        assert!(s.words.iter().enumerate().any(|(pc, &word)| {
            let i = disasm::decode(word, 16 * pc as u32).unwrap().inst;
            i.guard.is_some() && matches!(i.opc, Opc::Ldg { .. })
        }));
        for n in [0, 16, 32] {
            let data: Vec<u32> = (0..n * words).map(|i| i as u32 + 3).collect();
            let mut expected = data.clone();
            expected.resize(32 * words, 113);
            let l = Launch {
                grid: [1, 1, 1],
                bufs: vec![("src", u32s(if data.is_empty() { &[0] } else { &data })), ("dst", vec![0xff; 32 * words * 4])],
                scalars: vec![("n", n as u64)],
            };
            let (want, got) = differential(&cu, &k, &l);
            assert_eq!(want[1], u32s(&expected));
            assert_bits("predicated load", &l, &want, &got);
        }
    }
}

#[test]
fn blackwell_live_s3e_divrem() {
    let Some(cu) = device() else { return };
    let k = one(
        r#"{ divrem: {workgroup_size: 64
        a: shader.buffer(u32) b: shader.buffer(u32) dst: shader.buffer_rw(vec4u)
        main: fn() {
            let i=global_id().x
            let a=self.a[i]
            let b=self.b[i]
            self.dst[i]=vec4u(a/b,a%b,u32(i32(a)/i32(b)),u32(i32(a)%i32(b)))
        }
    }}"#,
        "divrem",
    );
    let mut rng = Rng(669);
    let mut a = Vec::new();
    let mut b = Vec::new();
    let mut expected = Vec::new();
    let edges: Vec<_> = (0..32)
        .flat_map(|s| {
            let v = 1u32 << s;
            [v - 1, v, v + 1]
        })
        .chain([u32::MAX])
        .collect();
    for i in 0..4096 {
        let x = if i % 2 == 0 { edges[(i / 2) % edges.len()] } else { rng.next() as u32 };
        let y = if i % 3 == 0 { rng.next() as u32 } else { edges[(i / 11) % edges.len()] };
        a.push(x);
        b.push(y);
        let d = if y == 0 { 1 } else { y };
        let xi = x as i32;
        let di = if xi == i32::MIN && y == u32::MAX { 1 } else { d as i32 };
        expected.extend([x / d, x % d, (xi / di) as u32, (xi % di) as u32]);
    }
    let l = Launch { grid: [64, 1, 1], bufs: vec![("a", u32s(&a)), ("b", u32s(&b)), ("dst", vec![0xff; 4096 * 16])], scalars: vec![] };
    let (want, got) = differential(&cu, &k, &l);
    assert_eq!(want[2], u32s(&expected));
    assert_bits("u32 and i32 div/rem", &l, &want, &got);
}

fn llm_proof(cu: &Cuda, k: SplashKernel, l: Launch, outputs: &[(&str, std::ops::Range<usize>)]) {
    let (want, got) = differential(cu, &k, &l);
    for &(name, ref range) in outputs {
        let i = l.bufs.iter().position(|(n, _)| *n == name).unwrap();
        let oracle = as_f32(&want[i][range.clone()]);
        assert!(
            oracle.iter().all(|v| v.is_finite()) && oracle.iter().any(|&v| v != 0.0),
            "{} {name}: empty or non-finite PTX result",
            k.name
        );
        for (mode, actual) in &got {
            let err = max_abs(&oracle, &as_f32(&actual[i][range.clone()]));
            eprintln!("{} {mode:?} {name} max_abs={err:e}", k.name);
            assert!(err <= 1e-4);
        }
    }
}

fn quant_k_launch(q6: bool) -> Launch<'static> {
    let (rows, units, cols) = (9, 5, 2);
    let bytes = if q6 { 224 } else { 144 };
    let mut rng = Rng(1857);
    let xb: Vec<u8> = (0..cols * units * 256).map(|_| rng.next() as u8).collect();
    let mut weights: Vec<u8> = (0..rows * units * bytes).map(|_| rng.next() as u8).collect();
    for block in weights.chunks_exact_mut(bytes) {
        if q6 {
            block[208..210].copy_from_slice(&half_bits(1.0 / 128.0).to_le_bytes());
        } else {
            block[..2].copy_from_slice(&half_bits(1.0 / 64.0).to_le_bytes());
            block[2..4].copy_from_slice(&half_bits(1.0 / 32.0).to_le_bytes());
        }
    }
    let scales: Vec<_> = (0..cols * units * 16).map(|i| (1 + i % 3) as f32 / 64.0).collect();
    Launch {
        grid: [2, 1, 1],
        bufs: vec![("w4", weights), ("xq4", xb), (if q6 { "xs" } else { "xs4" }, f32s(&scales)), ("dst", vec![0xff; 4 * rows * cols])],
        scalars: vec![
            ("n", rows as u64),
            ("k", (units * 256) as u64),
            ("m", cols as u64),
            ("w_row", (bytes * units) as u64),
            ("d_col", rows as u64),
        ],
    }
}

#[test]
fn blackwell_live_s3e_gemv_q4k() {
    let Some(cu) = device() else { return };
    llm_proof(&cu, one(LLM, "gemv_q4k"), quant_k_launch(false), &[("dst", 0..72)]);
}

#[test]
fn blackwell_live_s3e_gemv_q6k() {
    let Some(cu) = device() else { return };
    llm_proof(&cu, one(LLM, "gemv_q6k"), quant_k_launch(true), &[("dst", 0..72)]);
}

#[test]
fn blackwell_live_s3e_attention_d64() {
    let Some(cu) = device() else { return };
    let (q, k) = (67, 37);
    let launch = Launch {
        grid: [1, 2, 1],
        bufs: vec![
            ("q", f32s(&samples(q * 64, 21))),
            ("k", f32s(&samples(k * 64, 43))),
            ("v", f32s(&samples(k * 64, 65))),
            ("dst", vec![0xff; q * 64 * 4]),
        ],
        scalars: vec![
            ("nq", q as u64),
            ("nk", k as u64),
            ("scale", u64::from(0.125f32.to_bits())),
            ("q_row", 16),
            ("k_row", 16),
            ("v_row", 16),
            ("d_row", 16),
            ("q_head", (16 * q) as u64),
            ("k_head", (16 * k) as u64),
            ("v_head", (16 * k) as u64),
            ("d_head", (16 * q) as u64),
        ],
    };
    llm_proof(&cu, one(ATTENTION_D64, "attention_d64"), launch, &[("dst", 0..q * 64 * 4)]);
}

#[test]
fn blackwell_live_s3e_gated_delta_net_v4() {
    let Some(cu) = device() else { return };
    let (sv, tokens) = (128, 3);
    let inputs = sv * tokens;
    let states = sv * sv;
    let launch = Launch {
        grid: [32, 1, 1],
        bufs: vec![
            ("q4", f32s(&samples(inputs, 10))),
            ("k4", f32s(&samples(inputs, 20))),
            ("v", f32s(&samples(inputs, 30))),
            ("state4", f32s(&samples(states, 40))),
            ("g", f32s(&[-0.2, -0.5, -0.1])),
            ("beta", f32s(&[0.125, 0.25, 0.0625])),
            ("dst", vec![0xff; 4 * inputs]),
            ("dst4", vec![0xff; 4 * (inputs + states)]),
        ],
        scalars: vec![
            ("sv", 128),
            ("h", 1),
            ("n_tokens", 3),
            ("n_seqs", 1),
            ("gate_g", 1),
            ("q_heads", 1),
            ("k_heads", 1),
            ("q_h", 128),
            ("q_t", 128),
            ("q_s", 384),
            ("k_h", 128),
            ("k_t", 128),
            ("k_s", 384),
            ("v_h", 128),
            ("v_t", 128),
            ("v_s", 384),
        ],
    };
    llm_proof(&cu, one(LLM, "gated_delta_net_v4"), launch, &[("dst", 0..4 * inputs), ("dst4", 4 * inputs..4 * (inputs + states))]);
}

#[test]
fn blackwell_live_s3e_attn_decode() {
    let Some(cu) = device() else { return };
    let (d, dv, kc) = (32, 136, 135);
    let half = |n, seed| samples(n, seed).into_iter().flat_map(|x| half_bits(x).to_le_bytes()).collect();
    let mask: Vec<_> = (0..2 * kc).flat_map(|i| half_bits(if i % 7 == 0 { -65504.0 } else { 0.0 }).to_le_bytes()).collect();
    let launch = Launch {
        grid: [1, 2, 1],
        bufs: vec![
            ("q", f32s(&samples(2 * d, 15))),
            ("k", half(kc * d, 21)),
            ("v", half(kc * dv, 37)),
            ("mask", mask),
            ("dst", vec![0xff; 2 * dv * 4]),
        ],
        scalars: vec![
            ("d", d as u64),
            ("dv", dv as u64),
            ("kc", kc as u64),
            ("h", 1),
            ("hkv", 1),
            ("scale", u64::from(0.125f32.to_bits())),
            ("q_nb1", d as u64),
            ("q_nb2", (2 * d) as u64),
            ("k_nb1", d as u64),
            ("k_nb2", (kc * d) as u64),
            ("v_nb1", dv as u64),
            ("v_nb2", (kc * dv) as u64),
            ("m_nb1", kc as u64),
            ("d_nb1", dv as u64),
            ("d_nb2", dv as u64),
        ],
    };
    llm_proof(&cu, one(LLM, "attn_decode"), launch, &[("dst", 0..2 * dv * 4)]);
}
