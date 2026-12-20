//! One real check shares the sysroot and exercises the body verdict codec.
use super::*;

#[test]
fn effects_contracts_on_checked_bodies() {
    isolated_test!(effects_contracts_on_checked_bodies);
    crate::borrowck::event::set_check_scope();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let session = std::sync::Arc::new(crate::Session::default());
    let mut prog = Program::new(&session);
    let (core, deps) = crate::load_std_crates(&session, &mut prog).unwrap();
    let source = r#"
        use std::sync::{Arc, Mutex};
        use std::time::{Instant, Duration};

        #[makepad::no_alloc]
        pub fn lost_vec(_buf: Vec<i32>) {}
        #[makepad::no_alloc]
        pub fn lost_arc(_x: Arc<i32>) {}
        pub struct Packet(String);
        #[makepad::no_alloc]
        pub fn lost_packet(_x: Packet) {}
        #[makepad::no_alloc]
        pub fn alloc_box() -> Box<i32> { Box::new(1) }
        #[makepad::no_alloc]
        pub fn move_field(x: String) -> Packet { Packet(x) }
        #[makepad::no_alloc]
        pub fn returned(buf: Vec<i32>) -> Vec<i32> { buf }
        #[makepad::no_alloc_only]
        pub fn cleanup(_buf: Vec<i32>) {}
        #[makepad::no_alloc_only]
        pub fn grows(v: &mut Vec<i32>) { v.push(1); }
        #[makepad::no_lock]
        pub fn locking(m: &Mutex<i32>) { let _guard = m.lock(); }
        #[makepad::no_io]
        pub fn files() { let _f = std::fs::File::open("example"); }
        #[makepad::no_net]
        pub fn network() { let _s = std::net::TcpListener::bind("127.0.0.1:0"); }
        #[makepad::no_panic]
        pub fn panics(x: Option<i32>) -> i32 { x.unwrap() }
        #[makepad::no_panic]
        pub fn unchecked(xs: &[i32], n: usize) -> i32 { xs[n] }
        static STATE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        #[makepad::pure]
        pub fn shared() -> u32 { STATE.load(std::sync::atomic::Ordering::Relaxed) }
        #[makepad::pure]
        pub fn clock() -> Instant { Instant::now() }
        #[makepad::ui_thread]
        pub fn slow() { std::thread::sleep(Duration::from_secs(1)); }
        #[makepad::bounded_loop]
        pub fn spin(status: &std::sync::atomic::AtomicU32) {
            while status.load(std::sync::atomic::Ordering::Relaxed) != 0 {}
        }
        #[makepad::bounded_loop]
        pub fn stuck() { loop {} }
        #[makepad::rt_audio]
        pub fn audio(buf: &mut Vec<i32>) { longer(buf); grows(buf); }
        fn longer(buf: &mut Vec<i32>) { grows(buf); }
        #[makepad::irq_context]
        pub fn irq(buf: &mut Vec<i32>) { grows(buf); }
        #[makepad::no_lock]
        #[makepad::no_io]
        #[makepad::no_net]
        #[makepad::no_panic]
        #[makepad::pure]
        #[makepad::rt_audio]
        #[makepad::ui_thread]
        #[makepad::irq_context]
        pub fn clean(mut n: u32) { while n > 0 { n -= 1; } }
        #[makepad::bounded_loop]
        pub fn retry_budget(n: u32, mut step: impl FnMut() -> bool) {
            for _ in 0..n { if step() { break; } }
        }
        #[makepad::bounded_loop]
        pub fn finite_slice(xs: &[i32]) { for _ in xs.iter() {} }

        #[makepad::no_alloc]
        pub fn mapped(xs: &[i32], out: &mut Vec<i32>) {
            for _x in xs.iter().map(|x| { out.push(*x); *x }) {}
        }
        #[makepad::no_alloc]
        pub fn mapped_ok(xs: &[i32]) -> i32 { xs.iter().map(|x| *x).sum() }
        fn invoke<F: FnOnce()>(f: F) { f(); }
        fn discard<F: FnOnce()>(_f: F) {}
        #[makepad::no_alloc]
        pub fn callback(out: &mut Vec<i32>) { invoke(|| out.push(1)); }
        #[makepad::no_alloc]
        pub fn not_invoked(out: &mut Vec<i32>) { discard(|| out.push(1)); }
        pub trait Quiet { #[makepad::no_alloc] fn render(&self, out: &mut Vec<i32>); }
        pub trait Unknown { fn touch(&self); }
        pub struct Voice;
        impl Quiet for Voice { fn render(&self, out: &mut Vec<i32>) { out.push(1); } }
        #[makepad::no_alloc]
        pub fn guaranteed(v: &dyn Quiet, out: &mut Vec<i32>) { v.render(out); }
        #[makepad::no_alloc]
        pub fn dynamic(x: &dyn Unknown) { x.touch(); }
        #[makepad::no_alloc]
        pub fn pointer(f: fn()) { f(); }

        pub struct Guard;
        impl Drop for Guard { fn drop(&mut self) {} }
        #[makepad::lock_rank(0)] fn low() -> Guard { Guard }
        #[makepad::lock_rank(8)] fn high() -> Guard { Guard }
        fn inner() { let _lo = low(); }
        fn middle() { inner(); }
        pub fn inverted() { let _hi = high(); middle(); }
        pub trait Resource { #[makepad::lock_rank(0)] fn take(&self) -> Guard; }
        pub fn dynamic_order(x: &dyn Resource) { let _hi = high(); let _lo = x.take(); }
        pub fn ordered() { let _lo = low(); let _hi = high(); }
        pub fn released() { let hi = high(); drop(hi); inner(); }
        #[makepad::irq_context]
        pub fn too_high() { let _hi = high(); }
        #[makepad::irq_context]
        pub fn irq_safe() { let _lo = low(); }
        #[makepad::no_alloc]
        mod checked {
            #[makepad::allow_effect(no_alloc, reason = "cold telemetry")]
            pub fn audited(out: &mut Vec<i32>) { out.push(0); }
            pub fn sibling(out: &mut Vec<i32>) { out.push(0); }
        }
        #[makepad::no_alloc]
        pub fn recursive(x: bool, v: &mut Vec<i32>) { if x { cycle(v); } }
        fn cycle(v: &mut Vec<i32>) { recursive(false, v); v.push(0); }
    "#;
    let path = std::env::temp_dir().join(format!("relax-effects-{}.rs", std::process::id()));
    std::fs::write(&path, source).unwrap();
    let root = prog.load_crate_deferred("effects", path.to_str().unwrap(), 2021, crate::program_cfg(&session, &[]), deps).unwrap();
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    std::fs::remove_file(path).unwrap();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    assert!(relax_front::item_hints::has_effects(&prog));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, core);
    crate::check_bodies::FACT_CODEC_CHECK.with(|f| f.set(true));
    let (code, diagnostics, _) = check_crate_impl(&mut u, root, &[root], Vec::new(), false, false, None, None);
    assert_eq!(code, 1);
    let messages: Vec<_> = diagnostics.iter().filter(|d| d.severity == crate::diag::Severity::Error).map(|d| d.message.as_str()).collect();
    let errors = messages.join("\n");
    for expected in [
        "lost_vec -> Drop<Vec>", "lost_arc -> Drop<Arc>", "grows -> Vec::push", "locking -> Mutex::lock",
        "lost_packet -> Drop<String>", "alloc_box -> Box::new", "unchecked -> MIR assertion", "shared -> effects::STATE",
        "files -> File::open", "network -> TcpListener::bind", "panics -> Option::unwrap", "clock -> Instant::now",
        "slow -> std::thread::sleep", "spin -> unproven loop", "stuck -> unproven loop", "audio -> grows -> Vec::push",
        "irq -> grows -> Vec::push", "mapped -> {closure} -> Vec::push", "callback -> {closure} -> Vec::push",
        "render -> Vec::push", "dynamic ->", "pointer -> indirect function pointer",
        "inverted -> middle -> inner -> low (rank 0)", "dynamic_order -> take (rank 0)",
        "too_high -> high (rank 8)", "sibling -> Vec::push",
        "recursive -> cycle -> Vec::push",
    ] { assert!(errors.contains(expected), "missing {expected}\n{errors}"); }
    for clean in ["returned", "cleanup", "clean", "retry_budget", "finite_slice", "move_field", "mapped_ok", "not_invoked", "guaranteed", "ordered", "released", "irq_safe", "audited"] {
        assert!(!errors.contains(&format!("fn {clean} ")), "{clean}\n{errors}");
    }
    assert!(!errors.contains("audio -> longer"), "{errors}");
    let audit = relax_types::effects::audit(&u.prog, &u.prog.own_crates);
    assert_eq!(audit.len(), 1);
    assert!(audit[0].contains("checked::audited: allow_effect(alloc, dealloc, reason = \"cold telemetry\")"), "{audit:?}");
}
