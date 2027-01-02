//! Kernel smoke tests: compile, run natively and interpreted (bit-equal),
//! parallel = serial, reduce, emit, layouts, errors.

use makepad_script_compute_sched::kernel::KernelExt;
use makepad_script_compute::boundary::{LayoutFieldView, LayoutView};
use makepad_script_compute::kernel::{compile, compile_with, Engine, FieldTy};
use makepad_script_compute_sched::kernel::{compact};
use makepad_script_compute::Backend;

fn bits(v: &[f32]) -> Vec<u32> {
    v.iter().map(|x| x.to_bits()).collect()
}

const HEIGHTFIELD: &str = r#"
    let W = 256
    let pos = output(vec3)
    let nrm = output(vec3)
    let amp = param(8.0)
    fn height(x, z) { fbm2(vec2(x, z) * 0.02, 5, 2.0, 0.5) * amp + ridged2(vec2(z, x) * 0.01, 3) * amp }
    fn vertex(i) {
        let x = float(i % W)
        let z = float(i / W)
        let h = height(x, z)
        pos[i] = vec3(x, h, z)
        let dx = height(x + 1.0, z) - height(x - 1.0, z)
        let dz = height(x, z + 1.0) - height(x, z - 1.0)
        nrm[i] = normalize(vec3(-dx, 2.0, -dz))
    }
"#;

#[test]
fn heightfield_native_equals_interpreter_and_parallel() {
    let k = compile(HEIGHTFIELD).unwrap_or_else(|e| panic!("{:?}", e));
    let n = 256 * 64;
    let run = |mode: u8| {
        let mut pos = vec![0.0f32; n * 3];
        let mut nrm = vec![0.0f32; n * 3];
        let mut c = k.call();
        c.set_param("amp", 6.0);
        c.output("pos", &mut pos).unwrap();
        c.output("nrm", &mut nrm).unwrap();
        match mode {
            0 => c.run(n).unwrap(),
            1 => c.run_interp(n).unwrap(),
            _ => c.run_parallel(n, 4).unwrap(),
        };
        (pos, nrm)
    };
    let a = run(0);
    let b = run(1);
    let p = run(2);
    assert_eq!(bits(&a.0), bits(&b.0));
    assert_eq!(bits(&a.1), bits(&b.1));
    assert_eq!(bits(&a.0), bits(&p.0));
    assert!(a.0.iter().all(|x| x.is_finite()));
    assert!(k.parallel_safe);
}

#[test]
fn reduce_emit_and_layouts() {
    let sum = compile("let v = input(f32)\nfn reduce_sum(i) { v[i] * 2.0 }").unwrap();
    let data: Vec<f32> = (0..10000).map(|i| i as f32 * 0.001).collect();
    let mut c = sum.call();
    c.input("v", &data).unwrap();
    let serial = c.run(data.len()).unwrap().reduced;
    let mut c = sum.call();
    c.input("v", &data).unwrap();
    let parallel = c.run_parallel(data.len(), 3).unwrap().reduced;
    assert_eq!(bits(&serial), bits(&parallel));
    assert!((serial[0] - 99990.0).abs() < 1.0);

    // Emit: element i emits i % 3 records of 2 words.
    let em = compile("let seg = emit_buffer(2, 4)\nfn primitive(i) { for k in 0..(i % 3) { emit(seg, float(i), float(k)) } }").unwrap();
    let n = 10;
    let mut data = vec![0.0f32; n * 4 * 2];
    let mut counts = vec![0u32; n];
    let mut c = em.call();
    c.output("seg", &mut data).unwrap();
    c.output_u32("seg_count", &mut counts).unwrap();
    c.run(n).unwrap();
    let flat = compact(&data, &counts, 2, 4);
    assert_eq!(flat.len(), 2 * (0 + 1 + 2 + 0 + 1 + 2 + 0 + 1 + 2 + 0));
    assert_eq!(&flat[..6], &[1.0, 0.0, 2.0, 0.0, 2.0, 1.0]);

    // A host layout (a GPU instance struct): fields by name at offsets.
    const INST_FIELDS: &[LayoutFieldView<'static>] = &[
        LayoutFieldView { name: "pos", ty: FieldTy::Vec3, offset: 0 },
        LayoutFieldView { name: "phase", ty: FieldTy::F32, offset: 4 },
        LayoutFieldView { name: "id", ty: FieldTy::I32, offset: 5 },
    ];
    let layout = LayoutView { name: "Inst", stride: 8, fields: INST_FIELDS };
    let src = "let inst = output(Inst)\nfn instance(i) { inst[i].pos = vec3(float(i), 1.0, 2.0)\n inst[i].phase = 0.5\n inst[i].id = i * 2 }";
    let k = compile_with(src, &[layout], Backend::Native).unwrap();
    let mut out = vec![0.0f32; 8 * 3];
    let mut c = k.call();
    c.output("inst", &mut out).unwrap();
    c.run(3).unwrap();
    assert_eq!(&out[8..14], &[1.0, 1.0, 2.0, 0.0, 0.5, f32::from_bits(2)]);
    let e = compile_with("let inst = output(Inst)\nfn instance(i) { inst[i].speed = 1.0 }", &[layout], Backend::Native).unwrap_err();
    assert!(e[0].message.contains("has no field `speed`"), "{}", e[0].message);
}

#[test]
fn out_of_range_accesses_clamp_never_escape() {
    // Hostile indices: huge, negative, computed; every access stays inside.
    let k = compile("let src = input(f32)\nlet dst = output(f32)\nfn element(i) { dst[i * 7919 - 100000] = src[-i * 1000003] + src[2147483647] }").unwrap();
    let src = vec![1.0f32; 5];
    let mut dst = vec![0.0f32; 3];
    let mut guard = vec![0.0f32; 16];
    let mut c = k.call();
    c.input("src", &src).unwrap();
    c.output("dst", &mut dst).unwrap();
    c.run(1000).unwrap();
    assert!(dst.iter().all(|x| *x == 0.0 || *x == 2.0));
    guard[0] = 1.0;
    assert!(!k.parallel_safe, "non-local writes must not be split across threads");
}

#[test]
fn whole_ranges_run_past_the_cap_and_only_them() {
    let range = "let ranges = whole\nlet o = output(f32)\nlet n = param(10)\nfn element(i) { let s = 0.0\n for k in 0..int(n) { s = s + 1.0 }\n o[i] = s }";
    let stop = "let ranges = whole\nlet o = output(f32)\nlet n = param(10)\nfn element(i) { let k: int = 0\n while float(k) < n { k = k + 1 }\n o[i] = float(k) }";
    for backend in [Backend::Interp, Backend::Native] {
        for (src, n, got, over) in [(range, 5000.0, 5000.0, false), (stop, 1024.0, 1024.0, false), (stop, 5000.0, 1024.0, true)] {
            let k = compile_with(src, &[], backend).unwrap();
            let mut o = vec![0.0f32; 4];
            let mut c = k.call();
            c.set_param("n", n);
            c.output("o", &mut o).unwrap();
            let s = if backend == Backend::Interp { c.run_interp(4) } else { c.run(4) }.unwrap();
            assert_eq!((o[3], s.overflowed), (got, over), "{backend:?} n {n}: {src}");
        }
    }
}

#[test]
fn a_run_time_loop_past_its_cap_is_reported_not_cut_silently() {
    // for over a run-time range, while and loop: 1024 iterations at most,
    // and a loop that wanted more sets the call's overflow word.
    for (src, want) in [
        ("let o = output(f32)\nlet n = param(10)\nfn element(i) { let s = 0.0\n for k in 0..int(n) { s = s + 1.0 }\n o[i] = s }", [(10.0, 10.0, false), (1024.0, 1024.0, false), (5000.0, 1024.0, true)]),
        ("let o = output(f32)\nlet n = param(10)\nfn element(i) { let k: int = 0\n while float(k) < n { k = k + 1 }\n o[i] = float(k) }", [(10.0, 10.0, false), (1024.0, 1024.0, false), (5000.0, 1024.0, true)]),
        // `loop` counts entries: ending on the 1025th entry is reported.
        ("let o = output(f32)\nlet n = param(10)\nfn element(i) { let k: int = 0\n loop { if float(k) >= n { break }\n k = k + 1 }\n o[i] = float(k) }", [(10.0, 10.0, false), (1023.0, 1023.0, false), (5000.0, 1024.0, true)]),
    ] {
        for backend in [Backend::Interp, Backend::Native] {
            let k = compile_with(src, &[], backend).unwrap();
            for (n, got_n, over) in want {
                let mut o = vec![0.0f32; 4];
                let mut c = k.call();
                c.set_param("n", n);
                c.output("o", &mut o).unwrap();
                let s = if backend == Backend::Interp { c.run_interp(4) } else { c.run(4) }.unwrap();
                assert_eq!((o[3], s.overflowed), (got_n, over), "{backend:?} n {n}: {src}");
            }
        }
    }
}

/// An app's record table is registered once; a kernel compiled with a
/// different table under the same name fails with a mismatch error.
#[test]
fn a_layout_that_drifted_from_its_registered_table_is_an_error() {
    use makepad_script_compute::boundary::register_layout;
    const GOOD: &[LayoutFieldView<'static>] = &[LayoutFieldView { name: "pos", ty: FieldTy::Vec3, offset: 0 }, LayoutFieldView { name: "size", ty: FieldTy::F32, offset: 3 }];
    const DRIFTED: &[LayoutFieldView<'static>] = &[LayoutFieldView { name: "pos", ty: FieldTy::Vec3, offset: 0 }, LayoutFieldView { name: "size", ty: FieldTy::F32, offset: 4 }];
    let good = LayoutView { name: "DriftProbe", stride: 8, fields: GOOD };
    let drifted = LayoutView { name: "DriftProbe", stride: 8, fields: DRIFTED };
    assert!(register_layout(&good));
    assert!(register_layout(&good), "registering the same table again is fine");
    assert!(!register_layout(&drifted), "a second, different table under the name is refused");
    let src = "let out = output(DriftProbe)\nfn element(i) { out[i].size = 1.0 }";
    assert!(compile_with(src, &[good], Backend::Native).is_ok());
    let errors = compile_with(src, &[drifted], Backend::Native).err().expect("the drifted table must not compile");
    assert!(errors.iter().any(|e| e.message.contains("`DriftProbe` is not the registered one")), "{:?}", errors);
}

/// A caller can tell from outside which engine ran each call, and a call that fell back shows.
#[test]
fn a_kernel_reports_the_engines_that_ran_it() {
    let src = "let o = output(f32)\nfn element(i) { o[i] = float(i) }";
    let compiled = if cfg!(all(feature = "native-jit", any(target_arch = "aarch64", target_arch = "x86_64"))) { Engine::Native } else { Engine::Interpreter };
    for (backend, engine) in [(Backend::Native, compiled), (Backend::Interp, Engine::Interpreter)] {
        let k = compile_with(src, &[], backend).unwrap();
        assert_eq!(k.engine_runs().engine(), None, "nothing ran yet");
        let mut o = vec![0.0f32; 20_001];
        let mut c = k.call();
        c.output("o", &mut o).unwrap();
        c.run_parallel(20_001, 3).unwrap();
        let ran = k.engine_runs();
        assert_eq!(ran.engine(), Some(engine), "{backend:?}: {ran:?}");
        assert!(ran.native + ran.interpreter >= 20_001 / 4096, "counted per slice: {ran:?}");
        c.run_interp(1).unwrap();
        let after = k.engine_runs();
        assert_eq!(after.engine(), Some(Engine::Interpreter), "one interpreted slice shows");
        assert_eq!((after.since(&ran).interpreter, after.since(&ran).native), (1, 0));
        assert_eq!((after.wasm_host, after.wasm_worker, after.worker_links, after.worker_refusals), (0, 0, 0, 0));
    }
}
