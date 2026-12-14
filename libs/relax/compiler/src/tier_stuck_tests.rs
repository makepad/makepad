//! A hot fn never ends a run below O3 with nothing pending. The one way a body can name what only
//! the owner may make: its promoted constants (`&CONST-EXPR`) and a new vtable (each method a slot
//! nobody made yet), which a background build's front off the owner got no value for: its O3 build
//! gave up for good (STUCK below O3). And a hot fn whose callees came from the disk cache inlines
//! them: none is left a call for want of a front made already. And O3 code a warm launch links
//! from the disk cache that kept a callee as a call (incomplete: built before the callee could be
//! inlined) is built again once it can be, as the build that stored it would have been.
//! And a slot waiting for its O2 build leaves its O1 code in the disk cache: a run that ends
//! before that build gives the next launch an entry to link.

use super::*;

const SOURCE: &str = r#"
const fn three() -> u32 { 3 }
const K: u32 = 40 + three();
fn table() -> &'static [u32; 4] { &[3, 1, 4, K] }
fn pieces(x: u32) -> u32 {
    assert!(x < 1 << 20, "out of range: {x}");
    assert!(x != 1 << 19, "not this one: {}", x);
    x
}
pub fn hot(out: &mut u32) {
    let t = table();
    let one: &'static u32 = &(1 + K);
    let mut i = 0u32;
    let mut s = 0u32;
    while i < 64 { s = s.wrapping_add(t[(i & 3) as usize]).wrapping_add(pieces(i)).wrapping_add(*one); i += 1; }
    *out = s;
}
pub fn clamped(out: &mut u32) {
    *out = 2.5f32.clamp(0.0, 1.0).to_bits() ^ 'z'.to_digit(36).unwrap();
}
trait Shape { fn a(&self) -> u32; fn b(&self) -> u32; fn c(&self) -> u32; fn d(&self) -> u32; fn e(&self) -> u32; fn f(&self) -> u32; }
struct Sq(u32);
impl Shape for Sq {
    fn a(&self) -> u32 { self.0 } fn b(&self) -> u32 { self.0 + 1 } fn c(&self) -> u32 { self.0 + 2 }
    fn d(&self) -> u32 { self.0 + 3 } fn e(&self) -> u32 { self.0 + 4 } fn f(&self) -> u32 { self.0 + 5 }
}
#[inline(never)]
fn total(s: &dyn Shape) -> u32 { s.a() ^ s.b() ^ s.c() ^ s.d() ^ s.e() ^ s.f() }
pub fn dynsum(out: &mut u32) {
    let q = Sq(*out);
    *out = total(&q);
}
fn leaf(x: u32) -> u32 { x.rotate_left(5) ^ 0x9e37 }
fn h1(x: u32) -> u32 { leaf(x).wrapping_add(1) }
fn h2(x: u32) -> u32 { leaf(x ^ 3).wrapping_mul(7) }
fn mid(v: &mut [u32; 16]) { let mut i = 0; while i < 16 { v[i] = h1(v[i]) ^ h2(i as u32); i += 1; } }
pub fn spin(out: &mut u32) {
    let mut v = [*out; 16];
    let mut k = 0;
    while k < 8 { mid(&mut v); k += 1; }
    *out = v[3] ^ v[11];
}
pub fn sorted(out: &mut u32) {
    let mut v = [0u32; 200];
    let mut i = 0;
    while i < 200 { v[i] = (i as u32).wrapping_mul(2654435761) >> 7; i += 1; }
    v.sort_by_key(|x| *x ^ 5);
    *out = v[0] ^ v[100].rotate_left(3) ^ v[199];
}
fn main() {}
"#;

#[test]
fn hot_fns_reach_o3() {
    isolated_test!(hot_fns_reach_o3);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-tier-stuck-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "tier_stuck", false).unwrap();
    let def = |prog: &Program, n: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == n).then_some(id)
    }).unwrap();
    let (hot_d, clamped_d, dynsum_d) = (def(&prog, "hot"), def(&prog, "clamped"), def(&prog, "dynsum"));
    let (spin_d, sorted_d) = (def(&prog, "spin"), def(&prog, "sorted"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    assert!(u.tier1.is_some(), "the fixture needs O3");
    // as `makepad run` builds: candidate fronts off the owner (enable_pipelining)
    enable_pipelining(&u.prog.session.options);

    let run = |id: u32| -> u32 {
        let entry = unsafe { (&*up).fns[id as usize].code };
        let mut r = 0u32;
        unsafe { call_jit(up, entry, &mut r as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        r
    };
    // baseline code without RIR, turned hot: what a slot linked from the disk cache is when it heats up
    let ids: Vec<u32> = crate::owner::call(crate::owner::Class::Program, || {
        [hot_d, clamped_d].iter().map(|d| {
            let id = u.fn_id(FnKey::Inst(*d, Vec::new()));
            let c = unsafe { compile_fn(up, id) }.unwrap();
            u.install(id, &c.0, &c.2, c.1, 0).unwrap();
            id
        }).collect()
    });
    let expected: Vec<u32> = ids.iter().map(|&id| run(id)).collect();
    crate::owner::call(crate::owner::Class::Program, || {
        for &id in &ids {
            u.fns[id as usize].rir = None;
            u.fns[id as usize].o3.store(false, Ordering::Relaxed);
            unsafe { (*tier_rec(&u.slots, id).add(3)).store(T_QUEUED, Ordering::Release) };
            let FnKey::Inst(d, args) = u.fns[id as usize].key.clone() else { unreachable!() };
            u.front.unbuild(&(d, args));
        }
        // the census sees them: built by nothing, below O3
        let stuck = tier_stuck(&u);
        for &id in &ids {
            assert!(stuck.iter().any(|s| s.0 == id), "slot {} is below O3 with nothing pending: {:?}", u.fns[id as usize].name, tier_explain(&u, id).0);
        }
    });
    // a front whose body makes a new vtable, each method a slot nobody made yet (code from the disk
    // cache made none of them): the owner makes the vtable in its drain, the front is made, once
    let dynsum = crate::owner::call(crate::owner::Class::Program, || u.fn_id(FnKey::Inst(dynsum_d, Vec::new())));
    let front = crate::owner::call(crate::owner::Class::Program, || u.front.clone());
    assert!(prefront_slot(&front, dynsum), "the front of dynsum (a new 6-method vtable) was not made off the owner");
    // their O3 builds, off the owner as a tier worker runs them (rule I-PURE: the owner evaluates
    // the promoted constants between requests, the front lowers the body with their values)
    for &id in &ids {
        let name = crate::owner::call(crate::owner::Class::Program, || u.fns[id as usize].name.to_string());
        assert!(unsafe { compile_tier1(up, id) }, "the O3 build of {} gave up", name);
    }
    crate::owner::call(crate::owner::Class::Program, || {
        for &id in &ids {
            let k = crate::inspect::codever::kind_at(&u, u.fns[id as usize].code);
            assert_eq!(k.tier_name(), "O3", "{}", u.fns[id as usize].name);
            let note = O3_BUILD_NOTES.lock().unwrap_or_else(|e| e.into_inner()).get(&(&*u as *const Unit as usize, id)).cloned().unwrap_or_default();
            assert!(!note.contains("incomplete"), "{}: {}", u.fns[id as usize].name, note);
        }
        let stuck = tier_stuck(&u);
        assert!(stuck.is_empty(), "stuck below O3: {:?}", stuck.iter().map(|s| (u.fns[s.0 as usize].name.to_string(), s.1.clone())).collect::<Vec<_>>());
    });
    assert_eq!(ids.iter().map(|&id| run(id)).collect::<Vec<u32>>(), expected, "O3 code must compute what baseline code did");
    // an instance's promoted constants are one object, evaluated once by the owner for the slot's
    // body: the callees' (table, pieces, f32::clamp, char::methods::to_digit) whose bodies the O3
    // builds took
    crate::owner::call(crate::owner::Class::Program, || {
        let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
        let named: Vec<String> = u.front.body_consts.snapshot().keys().filter(|k| k.0 == epoch && !k.3).map(|k| u.fns[k.1 as usize].name.to_string()).collect();
        for want in ["tier_stuck::table", "tier_stuck::pieces", "f32::clamp", "char::methods::to_digit"] {
            assert!(named.iter().any(|n| n.ends_with(want)), "no promoted value evaluated for {}: {:?}", want, named);
        }
    });
    // hot fns whose callees came from the disk cache (code, no RIR): their O3 builds make the
    // callees' fronts and O1 builds and inline them. Two candidates that inline one callee (h1 and
    // h2 both call leaf; sort's stable_partition and small_sort share theirs) shared its one
    // lowering ahead, and a candidate that gave back lost those it took: needed again, never made
    // again, the candidate stayed a call for the run (sort_by_key 2.8x slower on warm launches)
    let warm: Vec<u32> = crate::owner::call(crate::owner::Class::Program, || {
        [spin_d, sorted_d].iter().map(|d| {
            let id = u.fn_id(FnKey::Inst(*d, Vec::new()));
            let c = unsafe { compile_fn(up, id) }.unwrap();
            u.install(id, &c.0, &c.2, c.1, 0).unwrap();
            id
        }).collect()
    });
    let warm_expected: Vec<u32> = warm.iter().map(|&id| run(id)).collect();
    let roots: Vec<u32> = crate::owner::call(crate::owner::Class::Program, || {
        // every slot as a warm launch links it: its code kept, no RIR, no front made
        for id in 0..u.fns.len() as u32 {
            if u.fns[id as usize].rir.take().is_some() {
                if let FnKey::Inst(d, args) = u.fns[id as usize].key.clone() {
                    u.front.unbuild(&(d, args));
                }
            }
        }
        let quicksort = (0..u.fns.len() as u32).find(|&id| u.fns[id as usize].compiled && u.fns[id as usize].name.ends_with("quicksort::quicksort"))
            .expect("sorting 200 keys runs the stable quicksort");
        let roots = vec![warm[0], quicksort];
        for &id in &roots {
            u.fns[id as usize].o3.store(false, Ordering::Relaxed);
            unsafe { (*tier_rec(&u.slots, id).add(3)).store(T_QUEUED, Ordering::Release) };
        }
        roots
    });
    for &id in &roots {
        assert!(unsafe { compile_tier1(up, id) }, "the O3 build of slot {} gave up", id);
    }
    crate::owner::call(crate::owner::Class::Program, || {
        for &id in &roots {
            let k = crate::inspect::codever::kind_at(&u, u.fns[id as usize].code);
            assert_eq!(k.tier_name(), "O3", "{}", u.fns[id as usize].name);
            // (a candidate left out for want of a front: "compiled, no RIR, not building")
            let note = O3_BUILD_NOTES.lock().unwrap_or_else(|e| e.into_inner()).get(&(&*u as *const Unit as usize, id)).cloned().unwrap_or_default();
            assert!(!note.contains("NOT built again"), "{} left a callee from the cache a call: {}", u.fns[id as usize].name, note);
        }
    });
    assert_eq!(warm.iter().map(|&id| run(id)).collect::<Vec<u32>>(), warm_expected, "O3 code must compute what the cached code did");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

const OPAQUE_SOURCE: &str = r#"
pub struct Handle { x: u32 }
impl Handle {
    pub fn get(&self) -> u32 { self.x.rotate_left(3) ^ 7 }
}
impl Clone for Handle {
    fn clone(&self) -> Self { Handle { x: self.x } }
}
fn main() {
    let h = Handle { x: 5 };
    let _ = h.clone().get();
}
// the loader build's statics check, as the CPU budget was when every app's start refused it: a
// plain fn reads an unmarked OnceLock; an op reads another, and a private fn only the op calls a third
static MACHINE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
pub fn machine_cores() -> usize { *MACHINE.get_or_init(|| 4) }
static NATIVE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
pub fn native_cores() -> usize { *NATIVE.get_or_init(native_only) }
static UNUSED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
fn native_only() -> usize { *UNUSED.get_or_init(|| 2) }
pub static LIMIT: usize = 8;
// a pub fn of a private module is no way in; a `pub use` of one is, and so is the drop of a type
// a pub fn gives out (unnameable, in that module)
mod inner {
    pub fn hidden() -> usize { *super::HIDDEN.get_or_init(|| 3) }
    pub fn shown() -> usize { *super::SHOWN.get_or_init(|| 5) }
    pub struct Lease;
    impl Drop for Lease {
        fn drop(&mut self) { super::RETURNED.get_or_init(|| 1); }
    }
}
pub use inner::shown;
pub fn lease() -> inner::Lease { inner::Lease }
static HIDDEN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
static SHOWN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
static RETURNED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
"#;

/// A provided crate's opaque type (as the loader binds makepad-script's ScriptHeap) keeps the
/// source bodies of its inherent methods: the owner's build lowers them, so their fronts are made
/// off the owner too. They were refused there as if every impl's method were bridged, and the O3
/// builds of their hot callers left them calls for the rest of the run ("its front is not made off
/// the owner: refused": ScriptHeap::heap_key and ::value under a text view's draw).
/// The same crate holds the loader build's provided-statics cases (boundary::statics): an unmarked
/// static a plain fn reaches fails with the runtime's refusal and the way in, marked `per_side` it
/// passes, an op's statics are the loader's, and the allow list passes a refusal but not a row that
/// names none. Ways in are what another crate can reach: a pub fn of a private module is none, a
/// `pub use` of it is one, and so is the drop of an unnameable type a pub fn gives out.
#[test]
fn an_opaque_types_own_methods_are_made_off_the_owner() {
    isolated_test!(an_opaque_types_own_methods_are_made_off_the_owner);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-opaque-front-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, OPAQUE_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "opaque_front", false).unwrap();
    let def = |prog: &Program, n: &str, kind: DefKind| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == kind && prog.name(id) == n).then_some(id)
    }).unwrap();
    let (handle_d, get_d, clone_d) = (def(&prog, "Handle", DefKind::Struct), def(&prog, "get", DefKind::AssocFn), def(&prog, "clone", DefKind::AssocFn));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    // the fixture's crate provided as the loader provides makepad-script: Handle an opaque handle
    // laid out as rustc does, no op listed
    unsafe extern "C" fn no_panic_text(_: *mut *const u8, _: *mut usize) {}
    let fixture = crate::provided::ProvidedCrate { name: "opaque_front".into(), shims: Default::default(), op_tails: Default::default(), types: Default::default(), layouts: Default::default(), per_side: Default::default(), shared: Default::default(), loader: Default::default(), last_panic: no_panic_text, source: 0, binding: 0, manifest: &[], table: Vec::new() };
    u.provided.push((krate, fixture));
    u.provided_types.insert(handle_d, 0);
    assert!(u.provided_rustc_layout(handle_d));
    // the owner's build lowers both from source (no bridge, no forward), so the front may as well
    for (d, what) in [(get_d, "an inherent method"), (clone_d, "a Clone its attribute does not list")] {
        assert!(matches!(unsafe { provided_fmt_hash(&mut u, d, &[], 0) }, Ok(None)), "{what}: the owner's build is its source body");
        assert!(provided_source_body(&u, d), "{what}: the owner lowers its source body, and the front was refused");
    }
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    enable_pipelining(&u.prog.session.options);
    let get = crate::owner::call(crate::owner::Class::Program, || u.fn_id(FnKey::Inst(get_d, Vec::new())));
    let front = crate::owner::call(crate::owner::Class::Program, || u.front.clone());
    assert!(prefront_slot(&front, get), "the front of Handle::get was not made off the owner");

    // the loader build's statics check over the same crate: native_cores is an op (its body rustc's)
    unsafe extern "C" fn no_op(_: *const *mut u8, _: *mut u8) -> u32 { 0 }
    let native = def(&u.prog, "native_cores", DefKind::Fn);
    let key = crate::provided::key(&u.prog, &u.tcx, native);
    u.provided[0].1.shims.insert(key, crate::provided::Shim { sig: "", slots: &[], f: no_op });
    let statics = |u: &Unit, allowed: &[(String, String)]| crate::owner::call(crate::owner::Class::Program, || crate::boundary::statics(u, &["opaque_front".to_string()], allowed, "allow.tsv"));
    let (report, failed) = statics(&*u, &[]);
    assert_eq!(failed, 3, "the unmarked MACHINE, SHOWN and RETURNED are the failures:\n{report}");
    let refusal = "static `opaque_front::MACHINE` (`OnceLock<usize>`) is laid out and run by rustc's std on the loader's side and by Relax's on this side (a lock, a lazy cell, a collection, a box or an Rc/Arc): reach it through an op of the crate (#[relax_api] fn), or mark it `#[relax_api(per_side)]`";
    assert!(report.contains(&format!("static\tFAIL\topaque_front::MACHINE\t{refusal}\n  reached\topaque_front::machine_cores\n")), "the runtime's refusal, and the plain fn it is reached through:\n{report}");
    assert!(!report.contains("NATIVE") && !report.contains("UNUSED"), "an op's body, and the fn only it calls, are rustc's:\n{report}");
    assert!(!report.contains("HIDDEN"), "a pub fn of a private module is no way in:\n{report}");
    assert!(report.contains("static\tFAIL\topaque_front::SHOWN\t") && report.contains("  reached\topaque_front::inner::shown\n"), "a `pub use` of a private module's fn is a way in:\n{report}");
    assert!(report.contains("static\tFAIL\topaque_front::RETURNED\t") && report.contains("  reached\topaque_front::inner::::drop [JIT code holds `opaque_front::inner::Lease`: the signature of `opaque_front::lease`]\n"), "the drop of a type a pub fn gives out is a way in, and the row says which signature hands JIT code the type:\n{report}");
    let rest = ["SHOWN", "RETURNED"].map(|s| (format!("opaque_front::{s}"), "a way in".to_string()));
    let allowed: Vec<_> = rest.iter().cloned().chain([("opaque_front::MACHINE".to_string(), "a refusal case".to_string())]).collect();
    let (report, failed) = statics(&*u, &allowed);
    assert!(failed == 0 && report.contains("static\tallowed\topaque_front::MACHINE\ta refusal case\n"), "a listed refusal passes:\n{report}");
    u.provided[0].1.per_side.insert(crate::provided::norm("opaque_front::MACHINE"));
    let (report, failed) = statics(&*u, &rest);
    assert_eq!(failed, 0, "marked per_side, JIT code keeps its own instance:\n{report}");
    let (report, failed) = statics(&*u, &allowed);
    assert!(failed == 1 && report.contains("allow\tFAIL\topaque_front::MACHINE\tlisted in allow.tsv"), "a listed static that is no refusal fails, so the list keeps to what is true:\n{report}");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The stable quicksort's O3 build keeps the sort's closure as a call (its verdict pending: its
/// code unverified) and is stored so; the next launch links that code, the closure's verdict clean
/// by then. Its O3 build turns the closure hot: the linked quicksort is queued again (a retier) and
/// its build inlines the closure. Before, the linked code was final: a warm sort_by_key ran the
/// cold run's quicksort for good, 2.3x slower than with the disk cache off.
#[test]
fn linked_incomplete_o3_is_built_again() {
    const PHASE: &str = "RELAX_LINKED_INCOMPLETE_O3_TEST";
    const DIR: &str = "RELAX_LINKED_INCOMPLETE_O3_TEST_DIR";
    let Ok(phase) = std::env::var(PHASE) else {
        let dir = std::env::temp_dir().join(format!("relax-linked-incomplete-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.rs"), SOURCE).unwrap();
        let mut said = String::new();
        for phase in ["cold", "warm"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jit::tier_stuck_tests::linked_incomplete_o3_is_built_again", "--nocapture", "--test-threads=1"])
                .env(PHASE, phase).env(DIR, &dir).env("RELAX_SPEC", "0")
                // (nothing turns hot by its counts: the O3 builds are the test's own, in order)
                .env("RELAX_O3_CALLS", "1000000000"));
            said += &format!("{phase}: {}\n{}\n", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success(), "{said}");
        }
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::path::PathBuf::from(std::env::var_os(DIR).unwrap());
    if phase == "cold" {
        // the input is the app: its bodies' verdicts are held (pending), so the key closure's code
        // is unverified and the verified sort calls it (unverified code is not inlined into it). A
        // flag set by hand was cleared by the closure's next O1 build (its verdict read clean)
        SPECV_HOLD.store(1, Ordering::Relaxed);
        CHECK_FIRST.store(false, Ordering::Relaxed);
        crate::borrowck::event::set_app_scope(vec![dir.join("input.rs").to_string_lossy().into_owned()]);
    } else {
        crate::borrowck::lazy::disable_gandalf();
    }
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), dir.join("input.rs").to_str().unwrap(), "tier_stuck", false).unwrap();
    let sorted_d = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == "sorted").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    enable_pipelining(&u.prog.session.options);
    let sorted = crate::owner::call(crate::owner::Class::Program, || {
        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
        cache.mode = crate::cache::Mode::On;
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        let id = u.fn_id(FnKey::Inst(sorted_d, Vec::new()));
        let c = unsafe { compile_fn(up, id) }.unwrap();
        u.install(id, &c.0, &c.2, c.1, 0).unwrap();
        id
    });
    let run = || -> u32 {
        let entry = unsafe { (&*up).fns[sorted as usize].code };
        let mut r = 0u32;
        unsafe { call_jit(up, entry, &mut r as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        r
    };
    let result = run();
    // the stable quicksort and the closure it calls (through sort_by_key's comparator); (the
    // checks read on the owner, asserted here: a panic on the owner prints nothing)
    let (quicksort, key_fn) = crate::owner::call(crate::owner::Class::Program, || {
        let q = (0..u.fns.len() as u32).find(|&id| u.fns[id as usize].compiled && u.fns[id as usize].name.ends_with("quicksort::quicksort"));
        let k = (0..u.fns.len() as u32).find(|&id| matches!(u.fns[id as usize].key, FnKey::Closure(_, _, p) if p == sorted));
        (q, k)
    });
    let (quicksort, key_fn) = (quicksort.expect("sorting 200 keys runs the stable quicksort"), key_fn.expect("the key closure has a slot"));
    let note = |u: &Unit, id: u32| O3_BUILD_NOTES.lock().unwrap_or_else(|e| e.into_inner()).get(&(u as *const Unit as usize, id)).cloned().unwrap_or_default();
    if phase == "cold" {
        // (every RIR dropped: the O3 build makes its candidates' fronts as a warm launch's does)
        crate::owner::call(crate::owner::Class::Program, || {
            for id in 0..u.fns.len() as u32 {
                if u.fns[id as usize].rir.take().is_some() {
                    if let FnKey::Inst(d, args) = u.fns[id as usize].key.clone() {
                        u.front.unbuild(&(d, args));
                    }
                }
            }
        });
        // (no worker builds a candidate's RIR beside this build: one that came meanwhile is kept a
        // call, and the walk does not reach the closure under it)
        queue::stop_workers(std::time::Duration::from_secs(10));
        assert!(unsafe { compile_tier1(up, quicksort) }, "the quicksort's O3 build gave up");
        let (n, spill) = crate::owner::call(crate::owner::Class::Program, || {
            u.flush_cache_records();
            let mut cache = u.cache.take().unwrap();
            let spill = cache.spill_take();
            u.cache = Some(cache);
            (note(&u, quicksort), spill)
        });
        assert!(n.contains("incomplete") && n.contains("unverified: again"), "the fixture: the quicksort keeps the unverified closure a call: {n}");
        eprintln!("cold: the quicksort's O3 build: {n}");
        assert!(spill.expect("records to write").write().unwrap() > 0);
        std::fs::write(dir.join("result"), result.to_string()).unwrap();
    } else {
        assert_eq!(result.to_string(), std::fs::read_to_string(dir.join("result")).unwrap(), "the linked code computes what the cold run's did");
        let (linked, waits, why) = crate::owner::call(crate::owner::Class::Program, || {
            let why = format!("closure #{key_fn} at O3 {}, compiled {}, quicksort #{quicksort} retiers {:?}; kept users {:?}; unverified left {:?}",
                u.fns[key_fn as usize].o3.load(Ordering::Relaxed), u.fns[key_fn as usize].compiled, u.retiers.get(&quicksort), u.kept_users,
                UNVERIFIED_LEFT.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|x| (x.1, x.2)).collect::<Vec<_>>());
            (u.fns[quicksort as usize].o3.load(Ordering::Relaxed) && u.fns[quicksort as usize].rir.is_none(), u.kept_users.get(&key_fn).is_some_and(|v| v.contains(&quicksort)), why)
        });
        assert!(linked, "the quicksort links its O3 code from the cache");
        assert!(waits, "the linked quicksort waits for the closure it kept a call: {why}");
        // (the retier below is queued: no worker may build it beside this thread's build)
        queue::stop_workers(std::time::Duration::from_secs(10));
        // the closure turns hot: its O3 build queues the linked quicksort again
        assert!(unsafe { compile_tier1(up, key_fn) }, "the closure's O3 build gave up");
        let retiers = crate::owner::call(crate::owner::Class::Program, || u.retiers.get(&quicksort).copied());
        assert_eq!(retiers, Some(1), "the linked quicksort is built again once the closure is hot");
        assert!(unsafe { compile_tier1(up, quicksort) }, "the quicksort's O3 build gave up");
        let (tier, inlined, n) = crate::owner::call(crate::owner::Class::Program, || {
            let k = crate::inspect::codever::kind_at(&u, u.fns[quicksort as usize].code);
            (k.tier_name(), u.fns[key_fn as usize].history().inlined_into.contains(&quicksort), note(&u, quicksort))
        });
        assert_eq!(tier, "O3");
        assert!(inlined, "the quicksort's build again inlines the closure: {n}");
        assert_eq!(run(), result, "O3 code must compute what the linked code did");
    }
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
}

const HINTED_SOURCE: &str = r#"
pub fn fit(x: u32) -> u32 {
    let len = |y: u32| y.wrapping_mul(3) ^ 5;
    len(x)
}
fn main() {}
"#;

/// A closure follows its fn's level, and a fn whose baseline code keeps running is hinted O2
/// (o2_base): the closure's first code is O1 and its O2 build is queued. That O1 code was left
/// out of the disk cache (the O2 build was to be the entry), and the O2 worker, the lowest
/// priority, rarely got to it before the run ended: the closure had no entry, and every warm
/// launch missed and built it again, recording nothing (a text layouter's closure, each warm run
/// of a widget bench). Each phase is one launch over the same cache; no worker runs, so the O2
/// build never comes.
#[test]
fn a_closure_of_a_hinted_fn_is_linked_by_the_next_launch() {
    const PHASE: &str = "RELAX_HINTED_CLOSURE_TEST";
    const DIR: &str = "RELAX_HINTED_CLOSURE_TEST_DIR";
    let Ok(phase) = std::env::var(PHASE) else {
        let dir = std::env::temp_dir().join(format!("relax-hinted-closure-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.rs"), HINTED_SOURCE).unwrap();
        let mut said = String::new();
        for phase in ["cold", "warm"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jit::tier_stuck_tests::a_closure_of_a_hinted_fn_is_linked_by_the_next_launch", "--nocapture", "--test-threads=1"])
                .env(PHASE, phase).env(DIR, &dir).env("RELAX_SPEC", "0"));
            said += &format!("{phase}: {}\n{}\n", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success(), "{said}");
        }
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    crate::borrowck::lazy::disable_gandalf();
    let dir = std::path::PathBuf::from(std::env::var_os(DIR).unwrap());
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), dir.join("input.rs").to_str().unwrap(), "hinted_closure", false).unwrap();
    let fit_d = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == DefKind::Fn && prog.name(id) == "fit").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    // (the queued O2 build stays queued: the run ends before it, as a short one does)
    queue::stop_workers(std::time::Duration::from_secs(10));
    // fit's lowering makes the closure's slot
    let (fit, closure) = crate::owner::call(crate::owner::Class::Program, || {
        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
        cache.mode = crate::cache::Mode::On;
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        let fit = u.fn_id(FnKey::Inst(fit_d, Vec::new()));
        unsafe { compile_fn(up, fit) }.unwrap();
        (fit, (0..u.fns.len() as u32).find(|&id| matches!(u.fns[id as usize].key, FnKey::Closure(_, _, p) if p == fit)))
    });
    let closure = closure.expect("fit's closure has a slot");
    if phase == "cold" {
        let (marked, recorded) = crate::owner::call(crate::owner::Class::Program, || {
            // fit's baseline code keeps running: its O2 build is queued, and it is hinted O2
            assert!(unsafe { o2_base(up, fit) });
            let marked = marked_hot(&u, closure);
            let before = u.cache.as_ref().unwrap().stats.recorded;
            // the closure's first call
            let _ = unsafe { compile_slot_locked(up, closure, false) };
            u.flush_cache_records();
            let recorded = u.cache.as_ref().unwrap().stats.recorded - before;
            let mut cache = u.cache.take().unwrap();
            if let Some(spill) = cache.spill_take() {
                assert!(spill.write().unwrap() > 0);
            }
            u.cache = Some(cache);
            (marked, recorded)
        });
        assert!(marked, "the fixture: the closure follows fit's O2 hint");
        assert_eq!(recorded, 1, "the closure's O1 code is its entry while its O2 build waits");
    } else {
        let (linked, misses, built) = crate::owner::call(crate::owner::Class::Program, || {
            let (misses, built) = (u.cache.as_ref().unwrap().stats.misses, u.stats.compiled);
            let linked = unsafe { ready_code_locked(up, closure) }.is_some();
            (linked, u.cache.as_ref().unwrap().stats.misses - misses, u.stats.compiled - built)
        });
        assert_eq!((linked, misses, built), (true, 0, 0), "the next launch links the closure: (linked, misses, builds) on it");
    }
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
}

const TLS_SOURCE: &str = r#"
use std::collections::HashMap;
fn main() {
    let mut m: HashMap<u32, u32> = HashMap::new();
    m.insert(1, 2);
}
"#;

/// A body that reads a `#[thread_local]` static (core's hash keys: every HashMap::new) is made off
/// the owner after the settle rebuild too. The rebuild gives the Unit a new front state, which has
/// none of the places the owner made before it; the owner's drain placed the static again for a
/// front that asked, found it placed already and published nothing, so every such front failed
/// for the rest of the run ("needs unit" at the place, all its tries) and the hot callers' O3
/// builds kept next_keys a call.
#[test]
fn a_thread_local_readers_front_is_made_after_the_settle_rebuild() {
    isolated_test!(a_thread_local_readers_front_is_made_after_the_settle_rebuild);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-tls-front-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, TLS_SOURCE).unwrap();
    let (prog, core, _) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "tls_front", false).unwrap();
    let core_def = |prog: &Program, n: &str, kind: DefKind| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == core && d.kind == kind && prog.name(id) == n && prog.def_path(id).contains("random")).then_some(id)
    }).unwrap();
    let (next_keys, keys) = (core_def(&prog, "next_keys", DefKind::Fn), core_def(&prog, "KEYS", DefKind::Static));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    enable_pipelining(&u.prog.session.options);
    let id = crate::owner::call(crate::owner::Class::Program, || u.fn_id(FnKey::Inst(next_keys, Vec::new())));
    // the owner placed KEYS before the rebuild (the first HashMap's build), then the rebuild's
    // replace: a new front state, the Unit's places kept
    crate::owner::call(crate::owner::Class::Program, || {
        assert!(u.thread_local_place(keys).is_some(), "KEYS is placed on the owner");
        let front = FrontShared::new(&u.prog.session);
        for (i, f) in u.fns.iter().enumerate() {
            front.slot_keys.insert(i as u32, f.key.clone());
        }
        u.front.retire_memos();
        queue::retire_front(&u.front);
        u.front = std::sync::Arc::new(front);
        set_shared_front(&mut u, core);
    });
    let front = crate::owner::call(crate::owner::Class::Program, || u.front.clone());
    assert!(prefront_slot(&front, id), "the front of next_keys was not made off the owner after the rebuild");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

const TAKE_SOURCE: &str = r#"
pub fn twice(x: u32) -> u32 { x.wrapping_mul(2) }
fn main() {
    let _ = twice(3);
}
"#;

/// A take that bails gives back the lowerings its preparations took (TakenBack), also one taken for
/// the normal body of a slot whose RIR is an O2 build's full body: callers below O2 inline that
/// normal body, built from a fresh lowering. The give-back asked only whether the slot had RIR,
/// kept it taken, and the next round needed its front made again: an O3 build left the candidate
/// out once the tries were spent (a large app's draw: i32::saturating_add, a damage walk's closure).
#[test]
fn a_bailed_take_gives_back_a_full_bodys_normal_lowering() {
    isolated_test!(a_bailed_take_gives_back_a_full_bodys_normal_lowering);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-take-back-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, TAKE_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "take_back", false).unwrap();
    let twice = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == DefKind::Fn && prog.name(id) == "twice").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    crate::owner::call(crate::owner::Class::Program, || {
        let u = unsafe { &mut *up };
        let id = u.fn_id(FnKey::Inst(twice, Vec::new()));
        let file = u.fns[id as usize].file;
        // an O2 build's full body, no normal body beside it, and the lowering made ahead for that
        let mut full = relax_backend::rir::Func::new("twice".into(), file);
        full.full = true;
        u.fns[id as usize].rir = Some(std::sync::Arc::new(full));
        assert!(needs_normal(&u.fns[id as usize]));
        give_back_lowered(u, id, relax_backend::rir::Func::new("twice".into(), file));
        {
            let _take = TakenBack::start();
            let f = take_lowered_ahead(u, id).expect("the lowering made ahead is taken");
            TakenBack::note(up, id, f);
            // (the take bails here: a later candidate needs a front)
        }
        assert!(matches!(u.front.lowered.lock().unwrap_or_else(|e| e.into_inner()).get(&id), Some(LoweredState::Ready(_))),
            "the bailed take kept the lowering for the full body's normal one: its next round needs the front made again");
    });
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A body checked ahead before the program's declarations were collected again (Tcx::collect_epoch
/// moves: a crate a cold demand load added after the first frame, a module, an edit) is lowered from
/// no more, and the check ahead skipped any key the map held: every later front of the slot failed
/// "stale" for the rest of the run, and the O3 builds of its callers left it out (an app's input
/// dispatch: hundreds of left-out lines). The stale body leaves the map and is checked again.
#[test]
fn a_front_checked_before_a_new_collection_is_made_again() {
    isolated_test!(a_front_checked_before_a_new_collection_is_made_again);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-stale-front-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, TAKE_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "stale_front", false).unwrap();
    let twice = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == DefKind::Fn && prog.name(id) == "twice").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    enable_pipelining(&u.prog.session.options);
    let id = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).fn_id(FnKey::Inst(twice, Vec::new())) });
    let front = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).front.clone() });
    assert!(prefront_slot(&front, id), "the first front of twice was not made off the owner");
    let key = (twice, Vec::new());
    assert!(front.ahead.contains_key(&key), "the first front left its checked body in the map");
    // a build took the lowering; then the declarations are collected again
    crate::owner::call(crate::owner::Class::Program, || {
        front.lowered.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        let _fw = front_write();
        unsafe { (*up).tcx.collect_epoch.fetch_add(1, Ordering::SeqCst) };
    });
    assert!(prefront_slot(&front, id), "the front of twice was not made again after the new collection");
    let epoch = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).tcx.collect_epoch.load(Ordering::SeqCst) });
    assert_eq!(front.ahead.get(&key).map(|(e, _)| e), Some(epoch), "the map holds the body checked under the new collection");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A patch moves the definitions of the file it edits to the file's new version, and a slot keeps
/// the file it was named in. The take compared a lowering made ahead (its body's file) with the
/// slot's own, so after a patch every front of a slot of that file was refused for the rest of the
/// run: an O3 take that needed one bailed after its rounds (a hot fn of a replaced or streamed
/// module never reached O3), and builds off the owner lowered it again on the owner. The take asks
/// for the file the slot's body is in now.
#[test]
fn a_front_made_after_a_patch_of_its_file_is_taken() {
    isolated_test!(a_front_made_after_a_patch_of_its_file_is_taken);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-patched-front-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, TAKE_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "patched_front", false).unwrap();
    let twice = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == DefKind::Fn && prog.name(id) == "twice").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    enable_pipelining(&u.prog.session.options);
    let id = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).fn_id(FnKey::Inst(twice, Vec::new())) });
    // the patch edits main: twice's text stays, its definition moves to the file's new version
    let file = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).prog.def(twice).file });
    let patched = TAKE_SOURCE.replace("twice(3)", "twice(4)");
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file, path: path.to_string_lossy().into_owned(), src: patched.into_bytes() }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    let (now, named) = crate::owner::call(crate::owner::Class::Program, || unsafe { let u = &*up; (u.prog.def(twice).file, u.fns[id as usize].file) });
    assert_ne!(now, named, "the patch moved twice to the file's new version, its slot kept the file it was named in");
    let front = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).front.clone() });
    assert!(prefront_slot(&front, id), "the front of twice was not made off the owner after the patch");
    let taken = crate::owner::call(crate::owner::Class::Program, || unsafe { take_lowered_ahead(&mut *up, id).is_some() });
    assert!(taken, "the lowering made ahead for twice after the patch was refused at its take");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A closure's front lowers it from its parent's checked body, and its take refuses a lowering
/// from a body the parent no longer has. The take of the parent's own lowering made ahead puts the
/// body that lowering came from (a new one), and the closure's next front found the old lowering,
/// said "already lowered" and counted as made: the tries went to a front no take could use, and
/// the O3 build of a hot caller left the closure out ("made, and needed again": 109 of 114
/// left-out lines of the runs of a scenario test of a large app, 11-20).
#[test]
fn a_closure_front_from_its_parents_old_body_is_made_again() {
    isolated_test!(a_closure_front_from_its_parents_old_body_is_made_again);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-closure-old-body-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, HINTED_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "closure_old_body", false).unwrap();
    let fit_d = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == DefKind::Fn && prog.name(id) == "fit").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    enable_pipelining(&u.prog.session.options);
    // fit's build makes the closure's slot
    let (fit, closure) = crate::owner::call(crate::owner::Class::Program, || {
        let u = unsafe { &mut *up };
        let fit = u.fn_id(FnKey::Inst(fit_d, Vec::new()));
        unsafe { compile_fn(up, fit) }.unwrap();
        (fit, (0..u.fns.len() as u32).find(|&id| matches!(u.fns[id as usize].key, FnKey::Closure(_, _, p) if p == fit)))
    });
    let closure = closure.expect("fit's closure has a slot");
    let front = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).front.clone() });
    assert!(prefront_slot(&front, closure), "the closure's first front was not made off the owner");
    // fit's lowering made ahead is taken: the parent's body is the new one that lowering came from
    crate::owner::call(crate::owner::Class::Program, || {
        let u = unsafe { &mut *up };
        let FnKey::Closure(cfile, _, _) = u.fns[closure as usize].key else { unreachable!() };
        let checked = crate::typeck::try_codegen_body(&u.prog, &u.tcx, fit_d, &[]).expect("fit's body is checked");
        assert_eq!(checked.file, cfile, "the fixture: the closure is in fit's body");
        let again = std::sync::Arc::new((*checked).clone());
        assert!(u.body_of(fit, cfile).is_none_or(|b| !std::sync::Arc::ptr_eq(b, &again)), "the fixture: fit's body is a new one");
        u.put_body(fit, again);
    });
    assert!(prefront_slot(&front, closure), "the closure's front was not made off the owner after its parent's new body");
    let taken = crate::owner::call(crate::owner::Class::Program, || unsafe { take_lowered_ahead(&mut *up, closure).is_some() });
    assert!(taken, "the closure's front after its parent's new body was refused at its take: lowered from the old body");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A hot fn whose O3 take gives way for a cause that lasts (TAKE_GIVES_WAY stands in for one: a
/// front never made off the owner, a wait that never ends) is tried again once per change, not
/// once per call. A take that gave way counted the slot again from the cost it had, over the
/// threshold, so its next call queued it for the same take: a live session's O3 workers ran ~68
/// builds a second for minutes with nothing edited (11-17). A build on the owner or an edit is a
/// change: one more take each. A slot in flight is no such cause: a take that meets one waits for
/// its end off the owner and builds.
#[test]
fn a_take_that_gives_way_waits_for_a_change() {
    isolated_test!(a_take_that_gives_way_waits_for_a_change);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-take-gives-way-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, TAKE_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "gives_way", false).unwrap();
    let def = |prog: &Program, n: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == DefKind::Fn && prog.name(id) == n).then_some(id)
    }).unwrap();
    let (twice, main) = (def(&prog, "twice"), def(&prog, "main"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    assert!(u.tier1.is_some(), "the fixture needs O3");
    enable_pipelining(&u.prog.session.options);
    // twice runs its first code under its count stub; its takes give way
    let id = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(FnKey::Inst(twice, Vec::new()));
        let c = unsafe { compile_fn(up, id) }.unwrap();
        u.install(id, &c.0, &c.2, c.1, 0).unwrap();
        let code = u.fns[id as usize].code;
        u.arm_counter_as(id, code, true);
        id
    });
    TAKE_GIVES_WAY.store(id, Ordering::Relaxed);
    let rec = crate::owner::call(crate::owner::Class::Program, || tier_rec(&u.slots, id) as usize) as *const AtomicU64;
    let state = || unsafe { (*rec.add(3)).load(Ordering::Acquire) };
    assert_eq!(state(), T_COUNTING, "twice counts its calls");
    // a call turned it hot and queued it (queue_counting, without the inbox: no worker runs here)
    let queue_again = || unsafe {
        let (code, stub) = ((*rec.add(1)).load(Ordering::Relaxed), (*rec.add(2)).load(Ordering::Relaxed));
        let _ = crate::owner::call(crate::owner::Class::Program, || SlotWord::of(&(&*up).slots, id).compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst));
        assert!((*rec.add(3)).compare_exchange(T_COUNTING, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst).is_ok(), "twice was counting");
    };
    queue_again();
    let mut takes = 0;
    loop {
        takes += 1;
        assert!(!unsafe { compile_tier1(up, id) }, "twice's take gave way");
        if state() != T_COUNTING || takes == 6 {
            break;
        }
        queue_again();
    }
    assert_eq!(takes, 2, "with nothing changed, a take that gave way counted twice again after each of its {} takes: each next call queued it for the same take", takes);
    assert_eq!(state(), T_QUEUED, "twice waits for a change: its calls are not counted");
    // `why-tier stuck` names it, and what it waits for
    crate::inspect::tierlog::drain();
    crate::owner::call(crate::owner::Class::Program, || {
        let stuck = tier_stuck(&u);
        assert!(stuck.iter().any(|s| s.0 == id && s.1.contains("nothing changed")), "twice is stuck below O3 and says why: {:?}", stuck);
    });
    // a build on the owner is a change: one more take, then it waits again
    crate::owner::call(crate::owner::Class::Program, || {
        let m = u.fn_id(FnKey::Inst(main, Vec::new()));
        let c = unsafe { compile_fn(up, m) }.unwrap();
        u.install(m, &c.0, &c.2, c.1, 0).unwrap();
    });
    rearm_bailed(up);
    assert_eq!(state(), T_COUNTING, "twice counts again after a build on the owner");
    queue_again();
    assert!(!unsafe { compile_tier1(up, id) }, "twice's take gave way again");
    assert_eq!(state(), T_QUEUED, "one take per change: twice waits for the next one");
    rearm_bailed(up);
    assert_eq!(state(), T_QUEUED, "nothing changed since: twice still waits");
    // a take that meets a slot in flight (a candidate's preparation waiting for another thread's
    // back end) waits for that flight's end off the owner and takes again: it builds, rather than
    // give way and wait for an unrelated change ("gave way on a wait again")
    TAKE_GIVES_WAY.store(u32::MAX, Ordering::Relaxed);
    let m = crate::owner::call(crate::owner::Class::Program, || u.fn_id(FnKey::Inst(main, Vec::new())));
    *TAKE_MEETS_FLIGHT.lock().unwrap() = Some((id, m));
    let waits = || crate::owner::BAILS[3].load(Ordering::Relaxed);
    let waits0 = waits();
    struct P(*mut Unit);
    unsafe impl Send for P {}
    let p = P(up);
    let (tx, rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let p = p;
        let me = crate::waits::me();
        crate::owner::call(crate::owner::Class::Program, || unsafe { begin_flight(p.0, m, me, &[m]) });
        tx.send(()).unwrap();
        // the flight ends once the take gave the owner back for it (bounded: a take that never
        // waits is the failure below, not a hang)
        let t0 = std::time::Instant::now();
        while waits() == waits0 && t0.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        crate::owner::call(crate::owner::Class::Program, || unsafe { end_flight(p.0, &[m]) });
    });
    rx.recv().unwrap();
    assert!(unsafe { compile_tier1(up, id) }, "twice's take met a slot in flight: it waited for the flight's end and built");
    holder.join().unwrap();
    assert_eq!(waits(), waits0 + 1, "the take met the flight once (a wait bail), then took again after its end");
    *TAKE_MEETS_FLIGHT.lock().unwrap() = None;
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

const EDIT_SOURCE: &str = r#"
pub fn hot(out: &mut u32) { *out = 6; }
pub struct Key { f: fn() -> u32 }
fn one() -> u32 { 1 }
fn two() -> u32 { 2 }
const KEY: Key = Key { f: one };
#[inline(always)]
fn call(k: &'static Key) -> u32 { (k.f)() }
pub fn keyed(out: &mut u32) { *out = call(&KEY); }
fn main() {
    let mut x = 0;
    hot(&mut x);
    keyed(&mut x);
}
"#;

/// A hot fn edited mid-run counts its calls again, in front of its patch's code, and returns to O3
/// within its normal count: whether the edit found it counting, at O3, in its counted (PGO)
/// window, with its O3 take running, or final by the verdict an earlier run stored (which the
/// settled state's periodic look counts again at a raised bar, final again unless its rate rose
/// to it, where it counts a slot this run made final again at the threshold). A patch left a slot marked queued (O3 code, a counted
/// window, a take) with its count stub gone, and a take it dropped left its slot the same: their
/// calls were never counted again, and a live app's edited draw ran O1 code for the rest of the
/// run (11-17). And a hot fn that calls through a fn pointer in constant data (a thread-local
/// key's getter, a known vtable's method) calls that function directly at O3 and inlines it; an
/// edit that points the constant at another function makes new data, which the next call and
/// the next O3 build follow.
#[test]
fn a_hot_fn_edited_mid_run_returns_to_o3() {
    isolated_test!(a_hot_fn_edited_mid_run_returns_to_o3);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-edited-hot-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, EDIT_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "edited_hot", false).unwrap();
    let def = |prog: &Program, n: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == DefKind::Fn && prog.name(id) == n).then_some(id)
    }).unwrap();
    let (hot, keyed, one, two) = (def(&prog, "hot"), def(&prog, "keyed"), def(&prog, "one"), def(&prog, "two"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    assert!(u.tier1.is_some(), "the fixture needs O3");
    enable_pipelining(&u.prog.session.options);
    let threshold = u.tier1.as_ref().unwrap().threshold;
    // hot runs its first code under its count stub
    let (id, file) = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(FnKey::Inst(hot, Vec::new()));
        let c = unsafe { compile_fn(up, id) }.unwrap();
        u.install(id, &c.0, &c.2, c.1, 0).unwrap();
        let code = u.fns[id as usize].code;
        u.arm_counter_as(id, code, true);
        (id, u.prog.def(hot).file)
    });
    let rec = crate::owner::call(crate::owner::Class::Program, || tier_rec(&u.slots, id) as usize) as *const AtomicU64;
    // its count stub is in the slot, in front of the code it runs, and its count starts below the threshold
    let counting = |what: &str| crate::owner::call(crate::owner::Class::Program, || unsafe {
        let u = &*up;
        let (code, stub) = ((*rec.add(1)).load(Ordering::Relaxed), (*rec.add(2)).load(Ordering::Relaxed));
        assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_COUNTING, "{what}: hot counts its calls");
        assert!(stub != 0 && SlotWord::of(&u.slots, id).load(Ordering::SeqCst) == stub, "{what}: hot's count stub is in its slot");
        assert_eq!(code, u.fns[id as usize].code, "{what}: the count stub runs hot's newest code");
        assert!(!u.fns[id as usize].o3.load(Ordering::Relaxed), "{what}: hot's code is not O3");
        let (now, _) = tier_clocks();
        tier_cost_now(rec, threshold, now).0
    });
    let run = || {
        let entry = unsafe { (&*up).fns[id as usize].code };
        let mut r = 0u32;
        unsafe { call_jit(up, entry, &mut r as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        r
    };
    // a call turned it hot and queued it (queue_counting, without the inbox: no worker runs here)
    let queue_again = || unsafe {
        let (code, stub) = ((*rec.add(1)).load(Ordering::Relaxed), (*rec.add(2)).load(Ordering::Relaxed));
        let _ = crate::owner::call(crate::owner::Class::Program, || SlotWord::of(&(&*up).slots, id).compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst));
        assert!((*rec.add(3)).compare_exchange(T_COUNTING, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst).is_ok(), "hot was counting");
    };
    let mut src = EDIT_SOURCE.to_string();
    let mut edit = |from: &str, to: &str| {
        src = src.replace(from, to);
        let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file, path: path.to_string_lossy().into_owned(), src: src.clone().into_bytes() }]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    };
    assert_eq!(run(), 6);
    // edited while counting: it counts on, in front of the patch's code
    edit("= 6;", "= 7;");
    counting("counting, then edited");
    assert_eq!(run(), 7);
    // edited at O3: it counts again from nothing, and its next take builds the edit at O3
    queue_again();
    assert!(unsafe { compile_tier1(up, id) }, "hot gets O3 code");
    assert!(u.fns[id as usize].o3.load(Ordering::Relaxed));
    edit("= 7;", "= 8;");
    let cost = counting("at O3, then edited");
    assert!(cost < threshold, "an edited O3 fn counts from nothing: cost {cost} of {threshold}");
    assert_eq!(run(), 8);
    queue_again();
    assert!(unsafe { compile_tier1(up, id) }, "the edited hot gets O3 code again");
    assert!(u.fns[id as usize].o3.load(Ordering::Relaxed));
    assert_eq!(run(), 8);
    // edited in its counted (PGO) window: the window of the old body closes, it counts again
    edit("= 8;", "= 9;");
    counting("at O3 again, then edited");
    queue_again();
    assert!(u.fns[id as usize].rir.is_some(), "hot's patch left its RIR for the counted build");
    assert!(unsafe { counted_build(up, id, false) }, "hot gets its counted build");
    assert!(COUNTING.lock().unwrap().iter().any(|e| e.id == id), "hot's counted window is open");
    assert_eq!(crate::inspect::codever::kind_at(&u, u.fns[id as usize].code).tier_name(), "counted", "its counted code says so (a profile's tier, versions), not O1");
    edit("= 9;", "= 10;");
    assert!(!COUNTING.lock().unwrap().iter().any(|e| e.id == id), "the counted window of hot's old body is closed");
    counting("in its counted window, then edited");
    assert_eq!(run(), 10);
    // a patch lands while its O3 take runs: the take is dropped, the slot counts again
    queue_again();
    TAKE_MEETS_PATCH.store(id, Ordering::Relaxed);
    assert!(!unsafe { compile_tier1(up, id) }, "a take a patch landed under is dropped");
    TAKE_MEETS_PATCH.store(u32::MAX, Ordering::Relaxed);
    counting("its take dropped by a patch");
    queue_again();
    assert!(unsafe { compile_tier1(up, id) }, "hot gets O3 code after its dropped take");
    assert_eq!(run(), 10);
    // final by the verdict an earlier run stored (a warm launch linking its code: never hot): the
    // settled state's periodic look counts it again at STORED_RISE x the threshold, and its sweep
    // makes it final again, the marks kept; edited while final, the settle's re-arm for the patch
    // counts it again, in front of the patch's code. A warm session re-decided its stored tiers at
    // the periodic look's second every launch, and built a few dozen O3s then
    edit("= 10;", "= 11;");
    counting("at O3, then edited before its stored verdict");
    let w5 = || unsafe { (*rec.add(5)).load(Ordering::Relaxed) };
    let final_now = |what: &str| crate::owner::call(crate::owner::Class::Program, || unsafe {
        let u = &*up;
        assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_FINAL, "{what}: hot is final");
        assert_eq!(SlotWord::of(&u.slots, id).load(Ordering::SeqCst), (*rec.add(1)).load(Ordering::Relaxed), "{what}: hot's slot calls its code, no count stub");
    });
    let rearm = |periodic: bool| crate::owner::call(crate::owner::Class::Program, || unsafe { settle_rearm_all(up, periodic) });
    let stored = |v: crate::cache::TierVerdict| crate::owner::call(crate::owner::Class::Program, || unsafe { stored_tier_verdict(&*up, id, v, false) });
    stored(crate::cache::TierVerdict::None);
    final_now("its stored verdict: never hot");
    assert_eq!(w5() & (STORED_FINAL | STORED_PARKED), STORED_FINAL, "a never-hot verdict marks hot final by a stored verdict, not parked");
    let (_, recounted, _) = rearm(true);
    assert!(recounted >= 1, "the periodic look counts hot among the stored decisions it recounts");
    counting("the periodic look over a stored verdict");
    assert_eq!(w5() & (STORED_FINAL | STORED_PARKED | STORED_RECOUNT), STORED_FINAL | STORED_RECOUNT, "a recount keeps the stored marks");
    // half a threshold over it: the check of its next call (rt_hot's) leaves it counting
    unsafe { tier_charge(rec, threshold + threshold / 2) };
    let (now, wall) = tier_clocks();
    assert_eq!(unsafe { tier_check(rec, threshold, now, wall) }, None, "a recount half a threshold over it counts on");
    let cost = counting("over the threshold, under a recount's bar");
    assert!(cost >= threshold, "the recount's cost is over the threshold: {cost} of {threshold}");
    assert_eq!(w5() & STORED_FINAL, STORED_FINAL, "a cost under the raised bar reopens nothing");
    assert!(crate::owner::call(crate::owner::Class::Program, || unsafe { settle_recount_end(&*up, id) }), "the sweep ends the recount");
    final_now("a recount under its bar");
    assert_eq!(w5() & (STORED_FINAL | STORED_PARKED | STORED_RECOUNT), STORED_FINAL, "final again by its stored verdict");
    // risen to the raised bar: its check queues it (rt_hot), the decision is this run's again
    rearm(true);
    counting("recounted again");
    unsafe { tier_charge(rec, STORED_RISE * threshold + threshold) };
    let (now, wall) = tier_clocks();
    assert!(unsafe { tier_check(rec, threshold, now, wall) }.is_some(), "a recount over its bar is for the queue (rt_hot queues it)");
    assert_eq!(w5() & (STORED_FINAL | STORED_RECOUNT), 0, "a rise clears the stored marks");
    stored(crate::cache::TierVerdict::None);
    final_now("its stored verdict again");
    assert_eq!(run(), 11);
    edit("= 11;", "= 12;");
    let (n, _, _) = rearm(false);
    assert!(n >= 1, "the settle's re-arm for a patch counts the stored decisions again");
    counting("final by a stored verdict, then edited");
    assert_eq!(w5() & (STORED_FINAL | STORED_PARKED), 0, "counting again clears the stored marks");
    assert_eq!(run(), 12);
    // made final by this run's own counts: the periodic look counts it again
    assert!(crate::owner::call(crate::owner::Class::Program, || unsafe { settle_final(&*up, id) }), "hot gets final from counting");
    assert_eq!(w5() & STORED_FINAL, 0, "this run's decision is no stored one");
    rearm(true);
    counting("final by this run's counts, then the periodic look");
    // parked by a stored verdict: final, its loops included, until a phase change re-arms it
    stored(crate::cache::TierVerdict::Parked);
    assert_eq!(w5() & (STORED_FINAL | STORED_PARKED), STORED_FINAL | STORED_PARKED, "a parked verdict marks hot parked and final by a stored verdict");
    let (_, _, kept) = rearm(true);
    assert!(kept >= 1, "the periodic look keeps a parked decision");
    final_now("the periodic look over a parked verdict");
    rearm(false);
    counting("parked by a stored verdict, then new code reached");
    assert_eq!(w5() & (STORED_FINAL | STORED_PARKED), 0, "counting again clears the parked marks");
    assert_eq!(run(), 12);
    // keyed calls through the fn pointer of constant data: at O3 a direct call, inlined, of the
    // function the pointer names (passes::simplify, RoReader::fn_slot)
    let k = crate::owner::call(crate::owner::Class::Program, || {
        let k = u.fn_id(FnKey::Inst(keyed, Vec::new()));
        let c = unsafe { compile_fn(up, k) }.unwrap();
        u.install(k, &c.0, &c.2, c.1, 0).unwrap();
        let code = u.fns[k as usize].code;
        u.arm_counter_as(k, code, true);
        k
    });
    let krec = crate::owner::call(crate::owner::Class::Program, || tier_rec(&u.slots, k) as usize) as *const AtomicU64;
    let run_keyed = || {
        let entry = unsafe { (&*up).fns[k as usize].code };
        let mut r = 0u32;
        unsafe { call_jit(up, entry, &mut r as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        r
    };
    let keyed_o3 = |what: &str| unsafe {
        let (code, stub) = ((*krec.add(1)).load(Ordering::Relaxed), (*krec.add(2)).load(Ordering::Relaxed));
        let _ = crate::owner::call(crate::owner::Class::Program, || SlotWord::of(&(&*up).slots, k).compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst));
        assert!((*krec.add(3)).compare_exchange(T_COUNTING, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst).is_ok(), "{what}: keyed was counting");
        assert!(compile_tier1(up, k), "{what}: keyed gets O3 code");
    };
    let inlined = |f: DefId| crate::owner::call(crate::owner::Class::Program, || {
        let c = u.fn_id(FnKey::Inst(f, Vec::new()));
        u.fns[c as usize].history().inlined_into.contains(&k)
    });
    assert_eq!(run_keyed(), 1);
    keyed_o3("first");
    assert!(inlined(one), "keyed's O3 build calls `one` through the constant's fn pointer directly, and inlines it");
    assert_eq!(run_keyed(), 1);
    // the constant points at `two` now: new data, which the next call and the next O3 build read
    edit("Key { f: one }", "Key { f: two }");
    assert_eq!(run_keyed(), 2, "the call follows the edited constant");
    keyed_o3("edited");
    assert!(inlined(two), "the edit's O3 build calls `two` directly, and inlines it");
    assert_eq!(run_keyed(), 2, "the edit's O3 code calls `two`");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

const LEFT_SOURCE: &str = r#"
const K1: u32 = 40 + 2;
const K2: u32 = 6 * 7;
extern "C" {
    fn relax_left_out_fixture_absent(x: u32) -> u32;
}
pub fn leaf(x: u32) -> u32 { if x == 0 { unsafe { relax_left_out_fixture_absent(x) } } else { x ^ 7 } }
pub fn mid(x: u32) -> u32 { leaf(x).wrapping_add(K2) }
pub fn root(x: u32) -> u32 { mid(x).wrapping_add(K1) }
fn main() {
    let _ = root(1);
}
"#;

/// An O3 build that leaves an inline candidate out is built again once per thing it waited on, and
/// never in a loop. One that waits on an item its fronts asked the owner's drain for is queued
/// again when the drain makes that item, not when a drain makes anything else (a large app's
/// decoder build was queued after every drain that made anything: 480 builds in a run, each leaving
/// the same allocator calls out). One whose front cannot be made off the owner and asked for
/// nothing (a call of a C function no loaded image defines: only the owner loads the program's
/// libraries) has that slot built on the owner once and is queued once; a later left-out needing
/// the same slot waits for nothing.
#[test]
fn a_left_out_build_is_built_again_once_per_thing_it_waited_on() {
    isolated_test!(a_left_out_build_is_built_again_once_per_thing_it_waited_on);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-left-out-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, LEFT_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "left_out", false).unwrap();
    let def = |prog: &Program, n: &str, kind: DefKind| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == kind && prog.name(id) == n).then_some(id)
    }).unwrap();
    let (root_d, mid_d, leaf_d) = (def(&prog, "root", DefKind::Fn), def(&prog, "mid", DefKind::Fn), def(&prog, "leaf", DefKind::Fn));
    let (k1, k2) = (def(&prog, "K1", DefKind::Const), def(&prog, "K2", DefKind::Const));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    let (root, mid, leaf) = crate::owner::call(crate::owner::Class::Program, || (u.fn_id(FnKey::Inst(root_d, Vec::new())), u.fn_id(FnKey::Inst(mid_d, Vec::new())), u.fn_id(FnKey::Inst(leaf_d, Vec::new()))));
    crate::inspect::tierlog::init();
    // (the owner runs the drain steps between its requests: each call below ends with them; a
    // worker may take a queued build at once, so the decision is read from the tier log)
    let retiers = |id: u32| crate::inspect::tierlog::history(id).0.map_or(0, |h| h.n[crate::inspect::tierlog::ev::RETIER as usize]);
    let drain = |w: Wanted| {
        let epoch = crate::owner::call(crate::owner::Class::Program, || u.tcx.collect_epoch.load(Ordering::SeqCst));
        want(unsafe { &*up }, w, epoch);
        crate::owner::call(crate::owner::Class::Job, const_drain);
        crate::owner::call(crate::owner::Class::Program, || ());
    };
    let epoch = crate::owner::call(crate::owner::Class::Program, || u.tcx.collect_epoch.load(Ordering::SeqCst));

    // root's build left mid out, its fronts having asked the drain for K1
    assert!(o3_left_out(up, root, mid, &[mid], &HashMap::new(), &[wanted_key(up as usize, &Wanted::Const(k1, Vec::new()), epoch)]), "mid has no RIR: its build waits on K1");
    crate::owner::call(crate::owner::Class::Program, || ());
    assert_eq!(retiers(root), 0, "built again before the item it waits on was made");
    drain(Wanted::Const(k2, Vec::new()));
    assert_eq!(retiers(root), 0, "built again after a drain that made something it did not wait on (K2)");
    drain(Wanted::Const(k1, Vec::new()));
    assert_eq!(retiers(root), 1, "not built again once the drain made K1, the item it waited on");
    drain(Wanted::Const(k1, Vec::new()));
    drain(Wanted::Const(k2, Vec::new()));
    assert_eq!(retiers(root), 1, "built again by later drains: one item it waited on builds it once");

    // leaf's front cannot be made off the owner, and it asks the drain for nothing
    let front = crate::owner::call(crate::owner::Class::Program, || u.front.clone());
    let notes = want_notes();
    let _ = PREFRONT_WHY.try_with(|w| w.set(AF_OK));
    assert!(!prefront_slot(&front, leaf), "the fixture's front was made off the owner: it must need the unit");
    let why = PREFRONT_WHY.try_with(|w| w.get()).unwrap_or(AF_OK);
    assert_eq!(want_notes(), notes, "the fixture's front asked the drain for something: it must need the owner itself");
    // mid's build leaves leaf out: leaf is built on the owner, then the build is queued, once
    let unmade: HashMap<u32, u8> = [(leaf, why)].into_iter().collect();
    assert!(o3_left_out(up, mid, leaf, &[leaf], &unmade, &[]), "leaf has no RIR: its build waits on the owner");
    crate::owner::call(crate::owner::Class::Program, || ());
    assert_eq!(retiers(mid), 1, "the build that waits on the owner is not queued again after the owner's drain");
    assert!(inline_body(&u.fns[leaf as usize]).is_some(), "the owner did not build the slot the left-out build needed");
    drain(Wanted::Const(k2, Vec::new()));
    assert_eq!(retiers(mid), 1, "built again by a later drain: the owner's build of its slot queues it once");
    // another build needing the same slot again (made, and needed again) waits for nothing more
    assert!(!o3_left_out(up, root, mid, &[leaf], &unmade, &[]), "a left-out needing a slot the owner built already waits again");
    crate::owner::call(crate::owner::Class::Program, || ());
    assert_eq!(retiers(root), 1, "queued again for a slot the owner built already: a loop");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

const DRAIN_UNIT_SOURCE: &str = r#"
const K1: u32 = 40 + 2;
pub fn root(x: u32) -> u32 { x.wrapping_add(K1) }
fn main() {
    let _ = root(1);
}
"#;

const DRAIN_OTHER_SOURCE: &str = r#"
fn main() {}
"#;

/// The owner's drain makes an item in the unit that noted it, whichever unit's code the owner runs
/// when the drain is served. A proc macro's call puts the owner inside the macro world's unit
/// (call_jit_in: that unit is the thread's), a wait in there serves the const_drain request of a
/// program front, and the drain read the program's ids in the macro world's program: a host
/// SIGSEGV in Unit::vtable / Unit::const_addr while a warm start built the macro world beside the
/// running program (2026-11-26).
#[test]
fn the_drain_makes_an_item_in_the_unit_that_noted_it() {
    isolated_test!(the_drain_makes_an_item_in_the_unit_that_noted_it);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-drain-unit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let unit_of = |name: &str, source: &str| {
        let path = dir.join(format!("{name}.rs"));
        std::fs::write(&path, source).unwrap();
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), name, false).unwrap();
        let k1 = prog.defs.iter().enumerate().find_map(|(i, d)| {
            let id = DefId(i as u32);
            (d.krate == krate && d.kind == DefKind::Const && prog.name(id) == "K1").then_some(id)
        });
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        (Unit::new(prog, tcx, core), k1)
    };
    // the program's unit, the runtime's
    let (mut u, k1) = unit_of("drain_unit", DRAIN_UNIT_SOURCE);
    let k1 = k1.unwrap();
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    // another unit with a program of its own, as the proc-macro world's is: K1's id is none of its
    let (mut w, _) = unit_of("drain_other", DRAIN_OTHER_SOURCE);
    w.aux = true;
    let wp = &mut *w as *mut Unit as usize;
    assert!((k1.0 as usize) >= w.prog.defs.len() || w.prog.def(k1).kind != DefKind::Const, "the fixture's constant is one in the other program too");
    let (epoch, other_epoch) = crate::owner::call(crate::owner::Class::Program, || (u.tcx.collect_epoch.load(Ordering::SeqCst), w.tcx.collect_epoch.load(Ordering::SeqCst)));
    assert_eq!(epoch, other_epoch, "the epochs differ: the drain's epoch check alone would drop the item");
    assert!(crate::owner::call(crate::owner::Class::Program, || u.front.consts.get(&(k1, Vec::new())).is_none()), "K1 was evaluated before the drain");
    // a program front notes K1; the owner's drain is served while it runs the other unit's code
    want(unsafe { &*up }, Wanted::Const(k1, Vec::new()), epoch);
    crate::owner::call(crate::owner::Class::Job, move || {
        let prev = CUR_UNIT.with(|c| c.replace(wp as *mut Unit));
        const_drain();
        CUR_UNIT.with(|c| c.set(prev));
    });
    assert!(crate::owner::call(crate::owner::Class::Program, || u.front.consts.get(&(k1, Vec::new())).is_some()), "the drain did not make K1 in the unit that noted it");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::mem::forget(w);
    std::fs::remove_dir_all(dir).unwrap();
}

const ASSOC_SOURCE: &str = r#"
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Op(pub u8);
impl Op {
    pub const A: Op = Op(1);
    pub const B: Op = Op(2);
    pub const C: Op = Op(3);
    pub const D: Op = Op(4);
    pub const E: Op = Op(5);
    pub const F: Op = Op(6);
    pub const G: Op = Op(7);
    pub const H: Op = Op(8);
    pub const I: Op = Op(9);
    pub const J: Op = Op(10);
    pub const K: Op = Op(11);
    pub const L: Op = Op(12);
    pub const M: Op = Op(13);
    pub const N: Op = Op(14);
    pub const O: Op = Op(15);
    pub const P: Op = Op(16);
}
pub fn pick(x: u8) -> Op {
    match x { 0 => Op::A, 1 => Op::B, 2 => Op::C, 3 => Op::D, 4 => Op::E, 5 => Op::F, 6 => Op::G, 7 => Op::H, 8 => Op::I, 9 => Op::J, 10 => Op::K, 11 => Op::L, 12 => Op::M, 13 => Op::N, 14 => Op::O, _ => Op::P }
}
pub fn code(o: Op) -> u8 {
    match o { Op::A => 1, Op::B => 2, Op::C => 3, Op::D => 4, Op::E => 5, Op::F => 6, Op::G => 7, Op::H => 8, Op::I => 9, Op::J => 10, Op::K => 11, Op::L => 12, Op::M => 13, Op::N => 14, Op::O => 15, _ => 0 }
}
fn main() {
    let _ = code(pick(1));
}
"#;

/// A front off the owner notes every associated constant its body names at once, as it notes free
/// ones, in expressions and in patterns. The lowering stops at the first constant nobody evaluated
/// yet, and a front makes WANT_ROUNDS lowerings around the owner's drain: a body naming more
/// associated constants than that never got its front off the owner ("needs unit"), and its hot
/// caller's O3 build left it out until the owner built it (a script VM's opcode dispatch on its
/// `Opcode::*` constants, its parser's step and operator table, a shader compiler's opcode: the
/// most common left-out of the test runs of 11-22..11-26).
#[test]
fn a_front_naming_many_associated_constants_is_made_off_the_owner() {
    isolated_test!(a_front_naming_many_associated_constants_is_made_off_the_owner);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-assoc-consts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, ASSOC_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "assoc_consts", false).unwrap();
    let def = |prog: &Program, n: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == DefKind::Fn && prog.name(id) == n).then_some(id)
    }).unwrap();
    let (pick_d, code_d) = (def(&prog, "pick"), def(&prog, "code"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    let (pick, code) = crate::owner::call(crate::owner::Class::Program, || (u.fn_id(FnKey::Inst(pick_d, Vec::new())), u.fn_id(FnKey::Inst(code_d, Vec::new()))));
    let front = crate::owner::call(crate::owner::Class::Program, || u.front.clone());
    assert!(prefront_slot(&front, pick), "the front of a body that returns 16 associated constants was not made off the owner");
    assert!(prefront_slot(&front, code), "the front of a body that matches on 15 associated constants was not made off the owner");
    let taken = crate::owner::call(crate::owner::Class::Program, || unsafe { (take_lowered_ahead(&mut *up, pick).is_some(), take_lowered_ahead(&mut *up, code).is_some()) });
    assert_eq!(taken, (true, true), "a front made off the owner was refused at its take (pick, code)");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

const TWIN_SOURCE: &str = r#"
pub struct S { a: Vec<u32> }
pub fn inner(s: &mut S, t: &S) -> u32 {
    s.a.push(t.a.len() as u32);
    s.a.len() as u32
}
pub fn outer(s: &mut S, t: &S) -> u32 {
    inner(s, t)
}
fn main() {
    let mut s = S { a: Vec::new() };
    let t = S { a: vec![1] };
    let _ = outer(&mut s, &t);
}
"#;

/// SPEC-V: an unverified-mode twin's front is made off the owner when it calls (aliasing-prone) a
/// callee that has no slot yet: its call goes to the callee's twin, named by a temporary reference
/// the take makes after the callee's slot. Before, the lowering needed the unit and nothing made
/// the callee's slot, so the twin's front failed for the rest of the run (a large app: a glyph lookup's
/// twin, whose base inlines the callee) and its hot caller's O3 build left it out every time.
#[test]
fn a_twins_front_is_made_when_its_callee_has_no_slot_yet() {
    isolated_test!(a_twins_front_is_made_when_its_callee_has_no_slot_yet);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-twin-front-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, TWIN_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "twin_front", false).unwrap();
    let def = |prog: &Program, n: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == DefKind::Fn && prog.name(id) == n).then_some(id)
    }).unwrap();
    let (outer_d, inner_d) = (def(&prog, "outer"), def(&prog, "inner"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    // outer and its twin have slots, inner none yet
    let (outer, twin) = crate::owner::call(crate::owner::Class::Program, || {
        let outer = u.fn_id(FnKey::Inst(outer_d, Vec::new()));
        (outer, u.fn_id(FnKey::Plain(outer)))
    });
    let inner_key = FnKey::Inst(inner_d, Vec::new());
    assert!(u.fn_map.get(&inner_key).is_none(), "the fixture's callee must have no slot yet");
    let front = crate::owner::call(crate::owner::Class::Program, || u.front.clone());
    assert!(prefront_slot(&front, twin), "the twin's front was not made off the owner: its callee had no slot");
    // the take makes the callee's slot, then its twin, and the twin's call goes there
    let func = crate::owner::call(crate::owner::Class::Program, || take_lowered_ahead(&mut u, twin)).expect("the twin's lowering is taken");
    let inner = u.fn_map.get(&inner_key).expect("the take made the callee's slot");
    let inner_twin = u.fn_map.get(&FnKey::Plain(inner)).expect("the take made the callee's twin");
    let calls: Vec<u32> = func.blocks.iter().flat_map(|b| b.insts.iter()).filter_map(|i| match i {
        relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) => Some(*c),
        _ => None,
    }).collect();
    assert!(calls.contains(&inner_twin), "the twin's call does not go to its callee's twin: {calls:?} (callee #{inner}, its twin #{inner_twin}, outer #{outer})");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

const CLOSURE_TWIN_SOURCE: &str = r#"
pub struct S { a: Vec<u32> }
pub fn inner(s: &mut S, t: &S) -> u32 {
    s.a.push(t.a.len() as u32);
    s.a.len() as u32
}
pub fn outer(s: &mut S, t: &S) -> u32 {
    let mut f = |k: u32| inner(s, t) + k;
    f(1)
}
fn main() {
    let mut s = S { a: Vec::new() };
    let t = S { a: vec![1] };
    let _ = outer(&mut s, &t);
}
"#;

/// SPEC-V: a closure's unverified-mode twin gets its front off the owner, lowered from its parent's
/// checked body in twin mode (its aliasing-prone call goes to the callee's twin). Before, the twin's
/// front took an instance's body only and failed ("no body") for the rest of the run, so the O3
/// build of a hot caller that inlines the closure's twin left it out (a large app: a view's draw closures).
#[test]
fn a_closures_twin_gets_its_front_off_the_owner() {
    isolated_test!(a_closures_twin_gets_its_front_off_the_owner);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-closure-twin-front-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, CLOSURE_TWIN_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "closure_twin_front", false).unwrap();
    let outer_d = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind == DefKind::Fn && prog.name(id) == "outer").then_some(id)
    }).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    // outer built (its lowering makes the closure's slot), then the closure's twin
    let (closure, twin) = crate::owner::call(crate::owner::Class::Program, || {
        let outer = u.fn_id(FnKey::Inst(outer_d, Vec::new()));
        unsafe { compile_fn(up, outer) }.unwrap();
        let closure = (0..u.fns.len() as u32).find(|&id| matches!(u.fns[id as usize].key, FnKey::Closure(_, _, p) if p == outer));
        (closure, closure.map(|c| u.fn_id(FnKey::Plain(c))))
    });
    let (closure, twin) = (closure.expect("outer's closure has a slot"), twin.unwrap());
    let front = crate::owner::call(crate::owner::Class::Program, || u.front.clone());
    assert!(prefront_slot(&front, twin), "the closure's twin's front was not made off the owner");
    // taken for the twin, lowered in twin mode: the closure's call to inner goes to inner's twin
    let func = crate::owner::call(crate::owner::Class::Program, || take_lowered_ahead(&mut u, twin)).expect("the twin's lowering is taken");
    let twins: Vec<u32> = func.blocks.iter().flat_map(|b| b.insts.iter()).filter_map(|i| match i {
        relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) => Some(*c),
        _ => None,
    }).filter(|&c| matches!(u.fns[c as usize].key, FnKey::Plain(_))).collect();
    assert!(!twins.is_empty(), "the closure's twin was lowered as verified code: no call goes to a twin (closure #{closure}, twin #{twin})");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

const ALLOCATOR_SOURCE: &str = r#"
use std::alloc::{GlobalAlloc, Layout, System};
struct Counting;
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { unsafe { System.alloc(l) } }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { unsafe { System.dealloc(p, l) } }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;
fn main() {
    let v = vec![1u32];
    let _ = v.len();
}
"#;

/// The front of core::heap::alloc (and its allocator-shim siblings) is made off the owner in a
/// program with a `#[global_allocator]`: the shim names the allocator static, which no body names,
/// and lowering ahead asked the owner for nothing when it found the static unpublished. A warm
/// launch's disk-cache code initializes that static without publishing it, so the fronts failed
/// ("needs unit") for the rest of the run, and every hot caller's O3 build left the four heap fns
/// out, built again after each drain that made anything (2425 loud lines in one run of a large app).
#[test]
fn the_allocator_shims_static_is_made_for_a_front_off_the_owner() {
    isolated_test!(the_allocator_shims_static_is_made_for_a_front_off_the_owner);
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-alloc-front-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("input.rs");
    std::fs::write(&path, ALLOCATOR_SOURCE).unwrap();
    let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "alloc_front", false).unwrap();
    crate::layout::set_root_crate(krate);
    let alloc_d = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == core && d.kind == DefKind::Fn && prog.name(id) == "alloc" && prog.def_path(id).ends_with("heap::alloc")).then_some(id)
    }).expect("core::heap::alloc");
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    let (allocator, _) = u.global_allocator().expect("the fixture's program has a #[global_allocator]");
    assert!(u.front.consts.get(&(allocator, Vec::new())).is_none(), "the fixture's allocator static must not be published yet");
    let id = crate::owner::call(crate::owner::Class::Program, || u.fn_id(FnKey::Inst(alloc_d, Vec::new())));
    let front = crate::owner::call(crate::owner::Class::Program, || u.front.clone());
    assert!(prefront_slot(&front, id), "the front of core::heap::alloc was not made off the owner: the allocator static was never asked for");
    assert!(u.front.consts.get(&(allocator, Vec::new())).is_some(), "the owner's drain did not publish the allocator static");
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}
