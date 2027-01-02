use super::*;

#[path = "../../../backend/tests/wasm_rt/mod.rs"]
mod wasm_rt;

fn interpreter(mut opts: StaticWasmOptions) -> StaticWasmOptions {
    // The test interpreter supports only void blocks. Save SP in a local
    // to avoid a result-bearing exit block on multi-return functions.
    opts.wasm.sp0 = true;
    opts
}

fn fixture(file: &str, memory64: bool) -> wasm_rt::Instance {
    let path = format!("{}/tests/{file}.rs", env!("CARGO_MANIFEST_DIR"));
    let opts = interpreter(StaticWasmOptions { memory64, ..Default::default() });
    let out = compile(&path, &[], &opts).unwrap();
    let instance = wasm_rt::Instance::new(&out.bytes).unwrap();
    assert_eq!(instance.mem64, memory64);
    instance
}

#[test]
fn simd128_add() {
    isolated_test!(simd128_add);
    let dir = Scratch::new();
    let path = dir.0.join("simd.rs");
    std::fs::write(&path, r#"
        use core::arch::wasm32::*;
        #[target_feature(enable = "simd128")]
        fn add(x: u32) -> v128 {
            u32x4_add(u32x4(x, x, x, x), u32x4(1, 2, 3, 4))
        }
        #[no_mangle]
        pub extern "C" fn lane(x: u32) -> u32 {
            let v: [u32; 4] = unsafe { core::mem::transmute(add(x)) };
            v[2]
        }
    "#).unwrap();
    let opts = interpreter(StaticWasmOptions {
        roots: RootSpec { main: None, exports: true, ..Default::default() }, ..Default::default()
    });
    let out = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    assert!(out.bytes.windows(3).any(|w| w == [0xfd, 0xae, 0x01]));
    let mut vm = wasm_rt::Instance::new(&out.bytes).unwrap();
    assert_eq!(vm.call_export("lane", &[39]).unwrap(), [42]);
    assert_eq!(vm.call_export("lane", &[u32::MAX as u64]).unwrap(), [2]);
}

#[test]
fn wasm32_loop_operands() {
    isolated_test!(wasm32_loop_operands);
    let dir = Scratch::new();
    let path = dir.0.join("loops.rs");
    std::fs::write(&path, r#"
        fn step(x: u32) -> u32 {
            (x / 7).rotate_left(11) ^ (x % 97) ^ (x % 0x8000_0001)
        }
        #[no_mangle] pub extern "C" fn run(mut x: u32, n: u32) -> u32 {
            let mut i = 0u32;
            while i < n {
                x = step(x).wrapping_add(i.wrapping_mul(123456789));
                i += 1;
            }
            x
        }
        #[no_mangle] pub extern "C" fn smaller(x: u32, y: u32) -> u32 {
            f32::from_bits(x).min(f32::from_bits(y)).to_bits()
        }
        fn recur(x: u32, y: u32, n: u32) -> u32 {
            if n == 0 { x } else { recur(y, x.wrapping_add(y), n - 1) }
        }
        #[no_mangle] pub extern "C" fn carry(n: u32) -> u32 { recur(1, 2, n) }
    "#).unwrap();
    let opts = interpreter(StaticWasmOptions {
        roots: RootSpec { main: None, ..Default::default() }, ..Default::default()
    });
    let out = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    let mut vm = wasm_rt::Instance::new(&out.bytes).unwrap();
    for x in [0, 7, 96, 0x8000_0000, 0x8000_0001, u32::MAX] {
        for n in [0u32, 1, 3, 37] {
            let mut r = x;
            for i in 0..n {
                let t = (r / 7).rotate_left(11) ^ (r % 97) ^ (r % 0x8000_0001);
                r = t.wrapping_add(i.wrapping_mul(123456789));
            }
            assert_eq!(vm.call_export("run", &[x.into(), n.into()]).unwrap(), [u64::from(r)]);
        }
    }
    let nan = 0x7fc0_0007;
    let neg = 0x8000_0000;
    for (x, y, bits) in [(0, neg, neg), (neg, 0, 0), (nan, neg, neg), (neg, nan, neg)] {
        assert_eq!(vm.call_export("smaller", &[x, y]).unwrap(), [bits]);
    }
    assert_eq!(vm.call_export("carry", &[12]).unwrap(), [377]);
}

#[test]
fn relocations_preserve_numeric_fields_beside_pointers() {
    isolated_test!(relocations_preserve_numeric_fields_beside_pointers);
    let dir = Scratch::new();
    let path = dir.0.join("fields.rs");
    std::fs::write(&path, r#"
        enum Tag { First, Second }
        struct Entry { name: &'static str, tag: Tag, values: [f32; 2] }
        const DATA: [Entry; 2] = [
            Entry { name: "one", tag: Tag::First, values: [2048.0, 0.0] },
            Entry { name: "two", tag: Tag::Second, values: [0.0, f32::from_bits(0x45000020)] },
        ];
        #[no_mangle] pub extern "C" fn check(i: usize) -> u32 {
            let e = &DATA[i];
            e.values[i].to_bits() ^ (e.name.as_bytes()[0] as u32)
        }
    "#).unwrap();
    let opts = interpreter(StaticWasmOptions {
        roots: RootSpec { main: None, ..Default::default() }, ..Default::default()
    });
    let out = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    let mut vm = wasm_rt::Instance::new(&out.bytes).unwrap();
    assert_eq!(vm.call_export("check", &[0]).unwrap(), [0x45000000 ^ u64::from(b'o')]);
    assert_eq!(vm.call_export("check", &[1]).unwrap(), [0x45000020 ^ u64::from(b't')]);
}

#[test]
fn compute32() {
    isolated_test!(compute32);
    fixture("wasm_size_compute", false).call_export("t0", &[]).unwrap();
}

#[test]
fn compute64() {
    isolated_test!(compute64);
    fixture("wasm_size_compute", true).call_export("t0", &[]).unwrap();
}

fn check_format(memory64: bool) {
    use std::{cell::RefCell, rc::Rc};
    // Stream the formatter's output. The small test VM has no memory.grow.
    let dir = Scratch::new();
    let path = dir.0.join("format.rs");
    std::fs::write(&path, r#"
        use std::fmt::{self, Write};
        extern "C" { fn js_console_log(ptr: *const u8, len: usize); }
        struct Log;
        impl Write for Log {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                unsafe { js_console_log(s.as_ptr(), s.len()) }
                Ok(())
            }
        }
        fn main() {
            let n = std::hint::black_box(18u32);
            write!(Log, "sum {n}").unwrap();
        }
    "#).unwrap();
    let opts = interpreter(StaticWasmOptions { memory64, ..Default::default() });
    let out = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    assert_eq!(out.imports, [("env".into(), "js_console_log".into())]);
    let mut i = wasm_rt::Instance::new(&out.bytes).unwrap();
    let logged = Rc::new(RefCell::new(Vec::new()));
    let output = logged.clone();
    i.bind("env", "js_console_log", Box::new(move |mem, args| {
        let start = args[0] as usize;
        output.borrow_mut().extend_from_slice(&mem[start..start + args[1] as usize]);
        Ok(vec![])
    }));
    i.call_export("t0", &[]).unwrap();
    assert_eq!(&*logged.borrow(), b"sum 18");
}

#[test]
fn format32() {
    isolated_test!(format32);
    check_format(false);
}

#[test]
fn format64() {
    isolated_test!(format64);
    check_format(true);
}

#[test]
fn aligned_statics32() {
    isolated_test!(aligned_statics32);
    fixture("wasm_size_data", false).call_export("t0", &[]).unwrap();
}

#[test]
fn aligned_statics64() {
    isolated_test!(aligned_statics64);
    fixture("wasm_size_data", true).call_export("t0", &[]).unwrap();
}

const HOST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/wasm_export/host.rs");

fn host(memory64: bool) {
    let roots = RootSpec { main: None, exports: true, symbols: vec!["choose".into()], ..Default::default() };
    let opts = interpreter(StaticWasmOptions { roots, memory64, ..Default::default() });
    let out = compile(HOST, &[], &opts).unwrap();
    assert_eq!(out.stats.total, out.bytes.len());
    for &(_, offset, len) in out.stats.fn_ranges.iter().chain(&out.stats.fn_alias_ranges) {
        if len != 0 { assert_eq!(out.bytes[offset + len - 1], 0x0b); }
    }
    let mut i = wasm_rt::Instance::new(&out.bytes).unwrap();
    assert_eq!(i.exports["__stack_pointer"], (3, 0));
    assert_eq!(i.exports["__indirect_function_table"], (1, 0));
    assert!(!i.exports.contains_key("branch"));
    assert_eq!(i.mem64, memory64);
    assert_eq!(i.table[0], None);
    assert!(i.table.len() >= 4);
    assert!(i.table[1..].iter().all(Option::is_some));
    assert_eq!(i.call_export("choose", &[0, 3]).unwrap(), [3]);
    assert_eq!(i.call_export("choose", &[1, 3]).unwrap(), [10]);
    assert_eq!(i.call_export("choose", &[2, 3]).unwrap(), [22]);
    assert_eq!(i.call_export("reduce", &[3]).unwrap(), [16]);
    let ptr = i.call_export("text", &[]).unwrap()[0] as usize;
    let text = b"preserve unused Splash statements";
    assert_eq!(&i.mem[ptr..ptr + text.len()], text);
    let slot = i.call_export("callback", &[]).unwrap()[0];
    let kernel = i.table[slot as usize].unwrap();
    assert_eq!(i.ftype(kernel).params, [0x7f; 6]);
    assert_eq!(i.ftype(kernel).results, [0x7f]);
    assert_eq!(i.call_export("dispatch", &[slot, 22]).unwrap(), [42]);
    let external = i.table.len() as u64;
    i.table.push(Some(kernel));
    assert_eq!(i.call_export("dispatch", &[external, 80]).unwrap(), [100]);
}

#[test]
fn host32() {
    isolated_test!(host32);
    host(false);
}

#[test]
fn host64() {
    isolated_test!(host64);
    host(true);
}

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> Self {
        let base = std::env::temp_dir().canonicalize().unwrap();
        for n in 0u64.. {
            let path = base.join(format!("relax-static-wasm-{}-{n}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{e}"),
            }
        }
        unreachable!()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

#[test]
fn cached_inline_chain_matches_cold() {
    use std::{fs, process::Command};
    // Each wasm32 window needs its own compiler process.
    const ROOT: &str = "RELAX_TEST_WASM_CHAIN";
    if let Some(dir) = std::env::var_os(ROOT) {
        let dir = Path::new(&dir);
        let opts = StaticWasmOptions {
            roots: RootSpec { main: None, ..Default::default() },
            cache_path: Some(dir.join("module.bin")), no_location_detail: true,
            ..Default::default()
        };
        let out = compile(dir.join("entry.rs").to_str().unwrap(), &[], &opts).unwrap();
        fs::write(dir.join("out.wasm"), out.bytes).unwrap();
        return;
    }

    let dir = Scratch::new();
    let run = |factor, offset, hit| {
        fs::write(dir.0.join("entry.rs"), format!(r#"
            static OFFSET: f32 = {offset}.0;
            fn scale(x: f32) -> f32 {{ x * {factor}.0 }}
            fn nested(x: f32) -> f32 {{ scale(x) + 1.0 }}
            #[no_mangle] pub extern "C" fn entry(x: f32) -> f32 {{ nested(x) + OFFSET }}
            #[no_mangle] pub extern "C" fn accumulate(mut x: f32, mut n: u32) -> f32 {{
                while n != 0 {{ x = nested(x); n -= 1; }}
                x + OFFSET
            }}
        "#)).unwrap();
        let name = "wasm_export::static_aot::tests::cached_inline_chain_matches_cold";
        let output = crate::test_child::output(Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env(ROOT, &dir.0).env("RELAX_WASM_TIMES", "1"));
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"), "{log}");
        assert_eq!(log.contains("cache emit"), hit, "{log}");
        fs::read(dir.0.join("out.wasm")).unwrap()
    };
    let initial = run(2, 4, false);
    assert_eq!(initial, run(2, 4, true));
    let edited = run(3, 4, true);
    assert_ne!(initial, edited);
    fs::write(dir.0.join("module.rir"), b"truncated").unwrap();
    assert_eq!(edited, run(3, 4, false));
    assert_ne!(edited, run(3, 5, false));
}

#[test]
fn trace_environment_is_ignored() {
    use std::process::Command;
    let dir = Scratch::new();
    let record = dir.0.join("splash.json");
    let text = b"preserve unused Splash statements";
    let hash = super::super::fnv64(text);
    std::fs::write(&record, format!(
        r#"{{"blocks":[{{"hash":"{hash:x}","items":[{{"start":0,"end":{},"used":false}}]}}]}}"#, text.len()
    )).unwrap();
    let name = "wasm_export::static_aot::tests::host32";
    let output = crate::test_child::output(Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1", "--nocapture"])
        .env("RELAX_TEST_CHILD", name)
        .env("RELAX_WASM_EXPORT", dir.0.join("trace.wasm"))
        .env("RELAX_WASM_EXPORT_BLOCKS", "1")
        .env("RELAX_WASM_EXPORT_SPLASH", record));
    assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}", String::from_utf8_lossy(&output.stderr));
    assert!(!dir.0.join("trace.wasm").exists());
}

#[test]
fn reject_forbidden_import() {
    isolated_test!(reject_forbidden_import);
    let dir = Scratch::new();
    let source = dir.0.join("bad.rs");
    std::fs::write(&source, r#"
        #[link(wasm_import_module = "other")]
        extern "C" { fn js_forbidden(); }
        fn main() { unsafe { js_forbidden() } }
    "#).unwrap();
    let dest = dir.0.join("bad.wasm");
    let error = compile_to_file(source.to_str().unwrap(), &[], &Default::default(), &dest).unwrap_err();
    assert!(error.contains("unsupported web imports: other.js_forbidden"), "{error}");
    assert!(!dest.exists());
}

#[test]
fn missing_and_empty_roots() {
    isolated_test!(missing_and_empty_roots);
    let dir = Scratch::new();
    let dest = dir.0.join("none.wasm");
    let mut opts = StaticWasmOptions::default();
    for message in ["missing root", "no static Wasm roots", "missing required C export absent"] {
        let e = compile_to_file(HOST, &[], &opts, &dest).unwrap_err();
        assert!(e.contains(message), "{e}");
        assert!(!dest.exists());
        if opts.roots.main.take().is_none() { opts.roots.symbols.push("absent".into()); }
        opts.roots.exports = false;
    }
}

#[test]
fn required_only_with_dependency() {
    isolated_test!(required_only_with_dependency);
    let dir = Scratch::new();
    let path = dir.0.join("lib.rs");
    std::fs::write(&path, r#"
        #[no_mangle] pub extern "C" fn selected(x: u32) -> u32 { dep::branch(0, x) }
        #[no_mangle] pub extern "C" fn another() {}
    "#).unwrap();
    let opts = interpreter(StaticWasmOptions {
        roots: RootSpec { main: None, exports: false, symbols: vec!["selected".into()], ..Default::default() },
        export_table: false, memory64: true, opt_objective: OptObjective::SizeRaw, ..Default::default()
    });
    let build = || compile(path.to_str().unwrap(), &[("dep", HOST)], &opts).unwrap().bytes;
    let first = build();
    assert!(first == build());
    let mut i = wasm_rt::Instance::new(&first).unwrap();
    assert!(!i.exports.contains_key("__indirect_function_table"));
    assert!(!i.exports.contains_key("another"));
    assert!(!i.exports.contains_key("choose"));
    assert_eq!(i.call_export("selected", &[123]).unwrap(), [123]);
}

#[test]
fn custom_entry_with_no_internal_table() {
    isolated_test!(custom_entry_with_no_internal_table);
    let dir = Scratch::new();
    let path = dir.0.join("main.rs");
    // Compilation must finish without entering the program.
    std::fs::write(&path, "fn main() { loop {} }").unwrap();
    let mut opts = StaticWasmOptions { memory64: true, ..Default::default() };
    opts.roots.main = Some("run".into());
    let build = |opts: &StaticWasmOptions| compile(path.to_str().unwrap(), &[], opts).unwrap().bytes;
    let i = wasm_rt::Instance::new(&build(&opts)).unwrap();
    assert!(i.exports.contains_key("run"));
    assert!(!i.exports.contains_key("t0"));
    assert_eq!(i.exports["__indirect_function_table"], (1, 0));
    assert_eq!(i.table, [None]);
    opts.growable_table = false;
    // Section 4, five bytes: one funcref table with min == max == 1.
    assert!(build(&opts).windows(7).any(|s| s == [4, 5, 1, 0x70, 1, 1, 1]));
}

#[test]
fn forwarders_redirect_direct_calls_but_preserve_cycles_and_addresses() {
    use relax_backend::rir::{Callee, Cls, Term};
    let wrapper = |to| {
        let mut f = Func::new("wrapper".into(), 0);
        let x = f.vreg(Cls::I);
        let r = f.vreg(Cls::I);
        f.params.push(x.into());
        f.push_ret(Cls::I);
        f.block();
        let call = f.ops.call(Callee::Fn(to), [x], [r]);
        f.blocks.at_mut(0).push(call, 0);
        f.blocks[0].term = Term::Ret1(r);
        f
    };
    let mut root = wrapper(1);
    let addr = root.vreg(Cls::I);
    root.blocks.at_mut(0).push(Inst::FnAddr(addr, 1), 0);
    let funcs = [(0, root), (1, wrapper(2)), (2, wrapper(3)),
        (3, wrapper(4)), (4, wrapper(5)), (5, wrapper(4)), (6, wrapper(7)), (7, wrapper(4))];
    let mut graph = graph::Graph::default();
    for (id, f) in funcs {
        graph.nodes.push(Some(graph::Node::pack(id, &f)));
        graph.order.push(id);
    }
    assert!(!graph.collapse(|id| id == 3).is_empty());
    let (_, funcs) = graph.finish(1);
    assert!(matches!(funcs[&0].ops.as_call(&funcs[&0].blocks.insts(0)[0]), Some(relax_backend::rir::CallRef { callee: Callee::Fn(3), .. })));
    assert!(matches!(funcs[&0].blocks.insts(0)[1], Inst::FnAddr(_, 1)));
    for (from, to) in [(4, 5), (5, 4), (6, 7), (7, 4)] {
        assert!(matches!(funcs[&from].ops.as_call(&funcs[&from].blocks.insts(0)[0]), Some(relax_backend::rir::CallRef { callee: Callee::Fn(id), .. }) if id == to));
    }
}

#[test]
fn private_aggregate_calls_require_a_fresh_partial_result_and_private_argument() {
    use relax_backend::rir::{any_call, CALL_SRET, Callee, Cls, IOp, Mem, NOALIAS, OWNED, Term, U32};
    use super::super::abi_opt;
    let word = Mem::Int(4, false);
    let mut g = Func::new("maybe".into(), 0);
    let [p, a, tag, field, value] = std::array::from_fn(|_| g.vreg(Cls::I));
    g.set_params([p, a, tag]);
    g.set_sret(Some(p));
    g.mark(a, OWNED);
    for v in [p, a] { g.mark(v, NOALIAS); }
    g.set_deref(a, 8);
    for _ in 0..3 { g.block(); }
    g.blocks.at_mut(0).set_insts(vec![Inst::Store(Mem::Int(1, false), p, 0, tag)], 0);
    g.blocks[0].term = Term::Branch(tag, 1, 2);
    g.blocks.at_mut(1).set_insts(vec![Inst::IBinI(IOp::Add, U32, field, a, 4), Inst::Load(word, value, field, 0),
        Inst::Store(word, p, 4, value)], 0);
    g.blocks[1].term = Term::Ret0;
    g.blocks[2].term = Term::Ret0;

    let mut f = Func::new("caller".into(), 0);
    let [dst, src, tag, x, y] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([tag]);
    f.set_rets([Cls::I, Cls::I]);
    let r = f.slot(8, 4);
    let s = f.slot(8, 4);
    f.slots[r as usize].set_ret(true);
    f.slots[s as usize].set_arg(true);
    f.block();
    f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(dst, r), Inst::SlotAddr(src, s),
        Inst::Store(word, src, 4, tag), f.ops.call_with(Callee::Fn(1), CALL_SRET, &[dst, src, tag], &[]),
        Inst::Load(Mem::Int(1, false), x, dst, 0), Inst::Load(word, y, dst, 4)], 0);
    f.blocks[0].term = Term::Ret2([x, y]);

    let mut rejected = BTreeMap::from([(0, Box::new(f.clone())), (1, Box::new(g.clone()))]);
    let bad = rejected.get_mut(&0).unwrap();
    bad.slots[s as usize].set_arg(false);
    bad.blocks.at_mut(0).insert(3, Inst::Store(word, dst, 4, tag), 0);
    abi_opt::promote(&mut rejected, &HashSet::from([0]), 2, 2, |_| {});
    assert_eq!(rejected[&1].params.iter().map(|p| p.key()).collect::<Vec<_>>(), g.params.iter().map(|p| p.key()).collect::<Vec<_>>());

    let mut funcs = BTreeMap::from([(0, Box::new(f)), (1, Box::new(g))]);
    abi_opt::promote(&mut funcs, &HashSet::from([0]), 2, 2, |_| {});
    assert_eq!(funcs[&1].rets(), [Cls::I, Cls::I]);
    assert!(!funcs[&1].any_marked(OWNED) && funcs[&1].sret().is_none());
    let calls: Vec<_> = funcs[&0].blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i, any_call!())).collect();
    assert!(!calls.is_empty() && calls.iter().all(|i| !funcs[&0].ops.as_call(i).unwrap().sret()));
    let mut m = wasm::Module::new(wasm::Options { compressed_data: true, sp0: true, ..Default::default() });
    for (&id, f) in &funcs {
        f.verify().unwrap();
        m.add_func(id, f);
    }
    m.export_func(0, "run");
    let link = super::super::Linked { vals: Default::default(), host: Default::default() };
    let out = m.finish(&relax_session::Options::default(), &link);
    assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
    let mut i = wasm_rt::Instance::new(&out.bytes).unwrap();
    assert!(i.types.iter().any(|t| t.results == [0x7f, 0x7f]));
    assert_eq!(i.call_export("run", &[0x1_ff]).unwrap(), [255, 511]);
    assert_eq!(i.call_export("run", &[0]).unwrap(), [0, 0]);
}

#[test]
fn narrow_direct_calls_keep_wide_table_arguments_and_signed_results() {
    for calls in [1, 4] {
        check_table_adapter(calls);
    }
}

fn check_table_adapter(calls: usize) {
    use relax_backend::rir::{Callee, Cls, Conv, Term, I32};
    let mut target = Func::new("target".into(), 0);
    let x = target.vreg(Cls::I);
    let y = target.vreg(Cls::I);
    let value = target.vreg(Cls::I);
    target.set_params([x, y]);
    target.push_ret(Cls::I);
    target.block();
    target.blocks[0].term = Term::Branch(y, 1, 2);
    for inst in [Inst::Iconst(value, -9), Inst::Conv(Conv::IntToInt(I32), value, x)] {
        let b = target.block() as usize;
        target.blocks.at_mut(b).push(inst, 0);
        target.blocks[b].term = Term::Ret1(value);
    }

    let mut caller = Func::new("caller".into(), 0);
    let x = caller.vreg(Cls::I);
    let y = caller.vreg(Cls::I);
    let fp = caller.vreg(Cls::I);
    let zero = caller.vreg(Cls::I);
    caller.set_params([x, y, fp]);
    caller.push_ret(Cls::I);
    caller.block();
    caller.blocks.at_mut(0).push(Inst::Iconst(zero, 0), 0);
    let mut arg = x;
    for _ in 0..calls {
        let r = caller.vreg(Cls::I);
        let call = caller.ops.call(Callee::Fn(1), [arg, zero], [r]);
        caller.blocks.at_mut(0).push(call, 0);
        arg = r;
    }
    let ret = caller.vreg(Cls::I);
    let call1 = caller.ops.call(Callee::Indirect(fp), [arg, y], [ret]);
    caller.blocks.at_mut(0).push(call1, 0);
    caller.blocks[0].term = Term::Ret1(ret);
    caller.verify().unwrap();
    target.verify().unwrap();
    let mut m = wasm::Module::new(wasm::Options { compressed_data: true, ..Default::default() });
    m.add_func(0, &caller);
    m.add_func(1, &target);
    m.export_func(0, "run");
    let slot = m.table_index(1);
    let link = super::super::Linked { vals: Default::default(), host: Default::default() };
    let out = m.finish(&relax_session::Options::default(), &link);
    assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
    let mut i = wasm_rt::Instance::new(&out.bytes).unwrap();
    let ty = i.ftype(i.table[slot as usize].unwrap());
    assert_eq!(ty.params, [0x7e, 0x7e]);
    assert_eq!(ty.results, [0x7e]);
    assert!(i.types.iter().any(|t| t.params == [0x7f, 0x7e] && t.results == [0x7f]));
    assert_eq!(i.call_export("run", &[0xffff_ffff, 0, slot as u64]).unwrap(), [u64::MAX]);
    assert_eq!(i.call_export("run", &[11, 1 << 40, slot as u64]).unwrap(), [(-9i64) as u64]);
}

#[test]
fn unresolved_edges_remove_stale_trace() {
    isolated_test!(unresolved_edges_remove_stale_trace);
    use relax_backend::rir::{Callee, Term};
    let mut f = Func::new("root".into(), 0);
    let b = f.block() as usize;
    let call = f.ops.call(Callee::Fn(4), [], []);
    f.blocks.at_mut(b).push(call, 0);
    f.blocks[b].term = Term::Ret0;
    let mut m = wasm::Module::new(wasm::Options { untraced_import: false, ..Default::default() });
    m.add_func(2, &f);
    m.table_index(7);
    let link = super::super::Linked { vals: Default::default(), host: Default::default() };
    let out = m.finish(&relax_session::Options::default(), &link);
    let e = validate(&out, 0, true, true, |id| format!("slot{id}")).unwrap_err();
    assert!(e.contains("slot2 -> slot4") && e.contains("unresolved table entry for slot7"), "{e}");
    let dir = Scratch::new();
    let path = dir.0.join("trace.wasm");
    std::fs::write(&path, b"stale").unwrap();
    super::super::export_failed(path.to_str().unwrap(), &e);
    assert!(!path.exists());
}

#[test]
fn incomplete_module_is_rejected() {
    let mut out = wasm::Output { bytes: Vec::new(), stats: Default::default(), imports: Vec::new() };
    let check = |out: &wasm::Output, n| validate(out, n, true, true, |id| format!("slot{id}")).unwrap_err();
    assert!(check(&out, 1).contains("unlinked"));
    out.stats.failed.push((3, "bad signature".into()));
    assert!(check(&out, 0).contains("bad signature"));
    out.stats.failed.clear();
    out.imports.push(("env".into(), "non_js".into()));
    assert!(check(&out, 0).contains("env.non_js"));
}

#[test]
fn custom_sections_keep_unreferenced_initializers() {
    isolated_test!(custom_sections_keep_unreferenced_initializers);
    let dir = Scratch::new();
    let dep = dir.0.join("dep.rs");
    let root = dir.0.join("main.rs");
    std::fs::write(&dep, r#"
        const BASE: &[u8] = b"format=makepad.font-assets.v1\nset=Latin\n";
        const fn manifest() -> [u8; BASE.len()] {
            let mut bytes = [0; BASE.len()];
            let mut i = 0;
            while i < BASE.len() { bytes[i] = BASE[i]; i += 1; }
            bytes
        }
        #[used]
        #[cfg_attr(target_arch = "wasm32", link_section = "makepad.font-assets.v1")]
        static HEADER: [u8; BASE.len()] = manifest();
    "#).unwrap();
    std::fs::write(&root, r#"
        #[used]
        #[unsafe(link_section = "makepad.font-assets.v1")]
        static ASSET: [u8; 24] = *b"asset=app/resources.ttf\n";
        #[used]
        #[link_section = "makepad.bytes"]
        static BINARY: [u8; 130] = [255; 130];
        fn main() {}
    "#).unwrap();
    let out = compile(root.to_str().unwrap(), &[("dep", dep.to_str().unwrap())], &Default::default()).unwrap();
    assert_eq!(out.stats.total, out.bytes.len());
    assert_eq!((out.stats.data, out.stats.names), (0, 0));
    let mut sections = BTreeMap::new();
    let mut input = &out.bytes[8..];
    while let Some((&id, mut body)) = input.split_first() {
        let len = count(&mut body).unwrap();
        (body, input) = body.split_at(len);
        if id != 0 { continue; }
        let len = count(&mut body).unwrap();
        let (name, payload) = body.split_at(len);
        assert!(sections.insert(std::str::from_utf8(name).unwrap(), payload).is_none());
    }
    assert_eq!(sections["makepad.font-assets.v1"], b"format=makepad.font-assets.v1\nset=Latin\nasset=app/resources.ttf\n");
    assert_eq!(sections["makepad.bytes"], &[255; 130]);
}

#[test]
fn cargo_workspace_exports_and_features() {
    isolated_test!(cargo_workspace_exports_and_features);
    let dir = Scratch::new();
    std::fs::create_dir_all(dir.0.join("src")).unwrap();
    std::fs::create_dir_all(dir.0.join("dep/src")).unwrap();
    std::fs::write(dir.0.join("Cargo.toml"), r#"
[workspace]
members = ["dep"]
[package]
name = "web_fixture"
edition = "2021"
version = "0.1.0"
[features]
host = []
[dependencies]
dep = { path = "dep" }
"#).unwrap();
    std::fs::write(dir.0.join("dep/Cargo.toml"), r#"
[package]
name = "dep"
edition = "2021"
version = "0.1.0"
"#).unwrap();
    std::fs::write(dir.0.join("dep/src/lib.rs"), r#"
        #[export_name = "wasm_dep"]
        pub extern "C" fn add(x: u32) -> u32 { x + 7 }
        #[no_mangle] pub extern "C" fn internal() {}
    "#).unwrap();
    std::fs::write(dir.0.join("src/main.rs"), r#"
        fn main() { loop {} }
        #[cfg(all(feature = "host", target_arch = "wasm32", pack_test))]
        #[no_mangle] pub extern "C" fn wasm_root(x: u32) -> u32 { dep::add(x) + 1 }
    "#).unwrap();
    std::env::set_current_dir(&dir.0).unwrap();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    std::env::set_var("RELAX_CACHE", "off");
    let opts = interpreter(StaticWasmOptions {
        roots: RootSpec {
            main: None, exports: false, all_crates: true, export_prefixes: vec!["wasm_".into()],
            symbols: vec!["wasm_root".into(), "wasm_dep".into()],
        },
        ..Default::default()
    });
    let args = ["web_fixture", "--features", "host", "--cfg", "pack_test"].map(String::from);
    let out = compile_workspace(&args, &opts).unwrap();
    let mut i = wasm_rt::Instance::new(&out.bytes).unwrap();
    assert_eq!(i.call_export("wasm_root", &[34]).unwrap(), [42]);
    assert_eq!(i.call_export("wasm_dep", &[34]).unwrap(), [41]);
    assert!(!i.exports.contains_key("internal"));
    assert!(compile_workspace(&args, &opts).err().unwrap().contains("fresh compiler process"));
}

#[test]
fn splash_trace_blanks_only_explicitly_unused_items() {
    let dir = Scratch::new();
    let path = dir.0.join("trace.json");
    let text = b"keep-this\nunused\nkeep-too";
    let hash = super::super::fnv64(text);
    std::fs::write(&path, format!(r#"{{
        "format":"relax-web-trace/1","splash":{{"items":[
            {{"block_hash":"{hash:016x}","start":0,"end":10,"used":true}},
            {{"block_hash":"{hash:016x}","start":10,"end":17,"used":false}},
            {{"block_hash":"{hash:016x}","start":17,"end":25,"used":null}}
        ]}}
    }}"#)).unwrap();
    let mut images = [(0, text.to_vec()), (1, b"unknown script text".to_vec())];
    let stats = super::super::splash_blank(path.to_str().unwrap(), &mut images);
    assert_eq!(stats, (1, 1, text.len(), 6, 1));
    assert_eq!(images[0].1, b"keep-this\n      \nkeep-too");
    assert_eq!(images[1].1, b"unknown script text");
}

#[test]
fn named_registration_calls_stay_separate() {
    isolated_test!(named_registration_calls_stay_separate);
    let dir = Scratch::new();
    let path = dir.0.join("modules.rs");
    std::fs::write(&path, r#"
        mod first {
            #[inline(never)] pub fn register(n: u32) -> u32 { (n ^ 1234).wrapping_mul(3) ^ n }
        }
        mod second {
            #[inline(never)] pub fn register(n: u32) -> u32 { (n ^ 5678).wrapping_mul(3) ^ n }
        }
        #[no_mangle] pub extern "C" fn run(n: u32) -> u32 {
            second::register(first::register(n))
        }
    "#).unwrap();
    let mut opts = interpreter(StaticWasmOptions {
        roots: RootSpec { main: None, ..Default::default() }, ..Default::default()
    });
    opts.wasm.names = true;
    let out = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    for name in ["first::register", "second::register"] {
        assert!(out.bytes.windows(name.len()).any(|s| s == name.as_bytes()), "{name}");
    }
    let mut instance = wasm_rt::Instance::new(&out.bytes).unwrap();
    let first = ((17 ^ 1234) * 3) ^ 17;
    assert_eq!(instance.call_export("run", &[17]).unwrap(), [((first ^ 5678) * 3) ^ first]);
}

#[test]
fn panic_locations_are_optional() {
    isolated_test!(panic_locations_are_optional);
    let dir = Scratch::new();
    let path = dir.0.join("diagnostic_site.rs");
    std::fs::write(&path, r#"
        #[no_mangle] pub extern "C" fn read(i: usize) -> u8 { [7, 11][i] }
        #[no_mangle] pub extern "C" fn divide(i: usize) -> usize { 42 / i }
        #[no_mangle] pub extern "C" fn line() -> u32 { core::panic::Location::caller().line() }
    "#).unwrap();
    let mut opts = interpreter(StaticWasmOptions {
        roots: RootSpec { main: None, ..Default::default() }, memory64: true, ..Default::default()
    });
    let has_file = |bytes: &[u8]| bytes.windows(b"diagnostic_site.rs".len()).any(|s| s == b"diagnostic_site.rs");
    let named = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    assert!(has_file(&named.bytes));
    opts.no_location_detail = true;
    let compact = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    assert!(!has_file(&compact.bytes));
    let mut instance = wasm_rt::Instance::new(&compact.bytes).unwrap();
    assert_eq!(instance.call_export("read", &[1]).unwrap(), [11]);
    assert_eq!(instance.call_export("line", &[]).unwrap(), [0]);
    assert_eq!(instance.call_export("divide", &[2]).unwrap(), [21]);
    for (name, arg) in [("read", 2), ("divide", 0)] {
        let mut i = wasm_rt::Instance::new(&compact.bytes).unwrap();
        assert_eq!(i.call_export(name, &[arg]), Err(wasm_rt::Trap::Trap("unreachable".into())));
    }
}

#[test]
fn linker_stack_bounds_match_the_shadow_stack() {
    isolated_test!(linker_stack_bounds_match_the_shadow_stack);
    let dir = Scratch::new();
    let path = dir.0.join("lib.rs");
    std::fs::write(&path, r#"
        extern "C" { static __stack_low: u8; static __stack_high: u8; }
        #[no_mangle] pub extern "C" fn low() -> usize { std::ptr::addr_of!(__stack_low) as usize }
        #[no_mangle] pub extern "C" fn high() -> usize { std::ptr::addr_of!(__stack_high) as usize }
    "#).unwrap();
    let mut opts = interpreter(StaticWasmOptions::default());
    opts.roots.main = None;
    opts.wasm.stack_size = 100_001;
    let out = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    assert!(out.imports.is_empty());
    let mut i = wasm_rt::Instance::new(&out.bytes).unwrap();
    assert_eq!(i.call_export("low", &[]).unwrap(), [0]);
    assert_eq!(i.call_export("high", &[]).unwrap(), [100_016]);
}

#[test]
fn web_sort_preserves_equal_keys_and_handles_odd_splits() {
    isolated_test!(web_sort_preserves_equal_keys_and_handles_odd_splits);
    let dir = Scratch::new();
    let path = dir.0.join("sort.rs");
    std::fs::write(&path, r#"
        #[no_mangle]
        pub extern "C" fn check(offset: u32) -> u32 {
            let mut v = [0u32; 97];
            for i in 0..v.len() { v[i] = offset + i as u32; }
            v.sort_by_key(|x| *x % 5);
            for i in 1..v.len() {
                let (a, b) = (v[i - 1], v[i]);
                if a % 5 > b % 5 || (a % 5 == b % 5 && a >= b) { return 1; }
            }
            v.sort_unstable();
            for i in 0..v.len() {
                if v[i] != offset + i as u32 { return 2; }
            }
            0
        }
    "#).unwrap();
    let opts = interpreter(StaticWasmOptions {
        roots: RootSpec { main: None, ..Default::default() }, ..Default::default()
    });
    let out = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    let mut i = wasm_rt::Instance::new(&out.bytes).unwrap();
    assert_eq!(i.call_export("check", &[2]).unwrap(), [0]);
}

#[test]
fn aggregate_fields32() {
    isolated_test!(aggregate_fields32);
    let dir = Scratch::new();
    let path = dir.0.join("fields.rs");
    // Use zero-sized elements so the interpreter needs no memory.grow.
    std::fs::write(&path, r#"
        trait Read { fn read(&self) -> u32; }
        impl Read for u32 { fn read(&self) -> u32 { *self } }
        #[inline(never)]
        fn fields(a: &[u32], b: &str, c: &dyn Read, d: Option<Box<()>>,
                  e: Result<u32, u32>, f: Vec<()>) -> u32 {
            let pair = (a, b);
            let copy = pair;
            copy.0[1] + copy.1.as_bytes()[0] as u32 + c.read()
                + d.is_some() as u32 + e.unwrap_or_else(|x| x + 1) + f.len() as u32
        }
        #[no_mangle]
        pub extern "C" fn check(x: u32) -> u32 {
            let a = [9, x, 12];
            let mut v = Vec::new();
            v.push(());
            v.push(());
            v.insert(1, ());
            v.extend_from_slice(&[(), ()]);
            v.resize(9, ());
            v.remove(0);
            let tail = v.split_off(2);
            if tail.len() != 6 { return 0; }
            let d = if x == 0 { None } else { Some(Box::new(())) };
            let e = if x == 0 { Err(12) } else { Ok(3) };
            fields(&a, "AZ", &x, d, e, v)
        }
    "#).unwrap();
    let opts = interpreter(StaticWasmOptions {
        roots: RootSpec { main: None, ..Default::default() }, ..Default::default()
    });
    let out = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    let mut i = wasm_rt::Instance::new(&out.bytes).unwrap();
    assert_eq!(i.call_export("check", &[0]).unwrap(), [80]);
    assert_eq!(i.call_export("check", &[7]).unwrap(), [85]);
}

#[test]
fn tls_placement_masks_empty_lazy_keys_before_reserving_flags() {
    isolated_test!(tls_placement_masks_empty_lazy_keys_before_reserving_flags);
    let dir = Scratch::new();
    let path = dir.0.join("keys.rs");
    std::fs::write(&path, r#"
        #![feature(thread_local)]
        use std::thread::LazyKey;
        #[thread_local] static CLEAN: LazyKey<u64> = LazyKey::new();
        #[thread_local] static DIRTY: LazyKey<u64> = LazyKey::new();
        #[thread_local] static LIVE: LazyKey<u64> = LazyKey::new();
    "#).unwrap();
    let mut opts = StaticWasmOptions::default();
    opts.wasm.shared_max_pages = Some(65536);
    let mut session = crate::Session::default();
    configure(&mut session, &opts).unwrap();
    let (prog, core, root) = crate::load_with_std(&Arc::new(session), path.to_str().unwrap(), "keys", false).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    u.aot_root_crate = Some(root);
    crate::owner::call(crate::owner::Class::Program, || {
        let defs = ["CLEAN", "DIRTY", "LIVE"].map(|name| crate::cache::tests::snapshot_def(&u, root, name));
        let layout = u.layout_of(u.tcx.const_ty(&u.prog, defs[0]).unwrap());
        // Intern in reverse order. Simulate different evaluator stack contents
        // in two empty keys and a key whose payload is initialized.
        for (i, &d) in defs.iter().enumerate().rev() {
            let sym = u.static_sym(d);
            let mut image = vec![if i == 0 { 0 } else { 0xab }; layout.size as usize];
            image[layout.fields[1] as usize] = u8::from(i == 2);
            u.syms.initial_data.lock().unwrap().insert(sym.id, image);
        }
        let [clean, dirty, live] = defs.map(|d| u.thread_local_place(d).unwrap());
        assert_eq!([clean.init, dirty.init, live.init], [None, None, Some(layout.size)]);
        let [a, b, c] = [clean, dirty, live].map(|p| u.syms.value(p.sym));
        assert_eq!([b - a, c - b], [u64::from(layout.size); 2]);
    });
}

/// A threaded build (`target_feature = "atomics"`): the runtime's imported shared memory, the
/// data copied in once by the start function (a further thread's instance keeps what the
/// program changed), each thread's own thread-locals behind `__tls_base`, the program's
/// `#[global_allocator]`, atomic ops, and no runtime-key imports.
fn check_threads(memory64: bool) {
    let dir = Scratch::new();
    let path = dir.0.join("threads.rs");
    std::fs::write(&path, r#"
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;
        use std::sync::atomic::{fence, AtomicI8, AtomicU16, AtomicU64, AtomicUsize, Ordering::*};
        use std::sync::{Mutex, OnceLock};

        struct Counting;
        static ALLOCS: AtomicUsize = AtomicUsize::new(0);
        unsafe impl GlobalAlloc for Counting {
            unsafe fn alloc(&self, l: Layout) -> *mut u8 { ALLOCS.fetch_add(1, Relaxed); System.alloc(l) }
            unsafe fn dealloc(&self, p: *mut u8, l: Layout) { System.dealloc(p, l) }
        }
        #[global_allocator]
        static GLOBAL: Counting = Counting;

        thread_local! {
            static COUNT: Cell<u32> = const { Cell::new(7) };
            static NAME: String = String::from("thread");
        }
        static LOCK: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        static ONCE: OnceLock<u64> = OnceLock::new();
        static A: AtomicI8 = AtomicI8::new(-3);
        static B: AtomicU16 = AtomicU16::new(0xfff0);
        static C: AtomicU64 = AtomicU64::new(1);

        #[no_mangle] pub extern "C" fn bump() -> u32 { COUNT.with(|c| { c.set(c.get() + 1); c.get() }) }
        #[no_mangle] pub extern "C" fn name_len() -> usize { NAME.with(|n| n.len()) }
        #[no_mangle] pub extern "C" fn allocs() -> usize { std::hint::black_box(Box::new(5u64)); ALLOCS.load(Relaxed) }
        #[no_mangle] pub extern "C" fn locked(x: u32) -> u32 { let mut v = LOCK.lock().unwrap(); v.push(x); v.iter().sum() }
        #[no_mangle] pub extern "C" fn once(x: u64) -> u64 { *ONCE.get_or_init(|| x) }
        #[no_mangle] pub extern "C" fn atomics(x: i8) -> i64 {
            let old = A.fetch_max(x, SeqCst) as i64;
            B.fetch_add(0x20, AcqRel);
            let _ = C.compare_exchange(1, 9, SeqCst, Relaxed);
            fence(SeqCst);
            old * 1_000_000 + A.load(SeqCst) as i64 * 100_000 + B.load(SeqCst) as i64 * 10 + C.load(SeqCst) as i64
        }
    "#).unwrap();
    let mut opts = interpreter(StaticWasmOptions {
        roots: RootSpec { main: None, ..Default::default() }, memory64, ..Default::default()
    });
    opts.wasm.shared_max_pages = Some(65536);
    opts.wasm.import_memory = true;
    let out = compile(path.to_str().unwrap(), &[], &opts).unwrap();
    assert!(out.imports.is_empty(), "{:?}", out.imports);
    // fetch_max of an i8: a compare-exchange loop on the 8-bit i64 form
    assert!(out.bytes.windows(2).any(|w| w == [0xFE, 0x4C]));
    let mut i = wasm_rt::Instance::new(&out.bytes).unwrap();
    assert!(i.mem_import && i.shared);
    assert!(i.datas.iter().all(Option::is_none), "the start function copied and dropped the data");
    for name in ["__tls_base", "__tls_size", "__tls_align", "__wasm_init_tls", "__stack_pointer"] {
        assert!(i.exports.contains_key(name), "{name}");
    }
    assert!(i.call_export("allocs", &[]).unwrap()[0] >= 1, "the program's #[global_allocator]");
    assert_eq!(i.call_export("bump", &[]).unwrap(), [8]);
    assert_eq!(i.call_export("bump", &[]).unwrap(), [9]);
    assert_eq!(i.call_export("name_len", &[]).unwrap(), [6]);
    assert_eq!(i.call_export("locked", &[3]).unwrap(), [3]);
    assert_eq!(i.call_export("once", &[42]).unwrap(), [42]);
    assert_eq!(i.call_export("atomics", &[5]).unwrap(), [(-2_499_831i64) as u64]);
    // another thread: its own instance on the same memory, its block in fresh (dirty) pages
    let main_tls = i.globals[2];
    let tls_size = i.globals[3] as usize;
    let block = i.mem.len();
    i.mem.resize(block + 65536, 0xAB);
    let mut t = wasm_rt::Instance::with_memory(&out.bytes, Some(std::mem::take(&mut i.mem))).unwrap();
    t.call_export("__wasm_init_tls", &[block as u64]).unwrap();
    assert!(t.mem[block..block + tls_size].iter().all(|b| *b == 0));
    assert_eq!(t.call_export("bump", &[]).unwrap(), [8], "the thread's own COUNT");
    assert_eq!(t.call_export("name_len", &[]).unwrap(), [6]);
    assert_eq!(t.call_export("locked", &[4]).unwrap(), [7], "the first instance's Vec");
    assert_eq!(t.call_export("once", &[7]).unwrap(), [42]);
    // the main thread again: its values kept
    i.mem = std::mem::take(&mut t.mem);
    assert_eq!(i.globals[2], main_tls);
    assert_eq!(i.call_export("bump", &[]).unwrap(), [10]);
    assert_eq!(i.call_export("locked", &[5]).unwrap(), [12]);
}

#[test]
fn threads32() {
    isolated_test!(threads32);
    check_threads(false);
}

#[test]
fn threads64() {
    isolated_test!(threads64);
    check_threads(true);
}
