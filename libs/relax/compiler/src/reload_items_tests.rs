//! Live edits that add or remove items: a `use` or a const in a fn body that is added or
//! replaced, an item a macro makes in a fn body, a removed impl (inherent, derived, a trait impl
//! code reaches without naming it, one another impl replaces, a `Drop` impl), and a statement
//! attribute on a `let`. After a patch the next call runs the new code; an edit the running
//! code cannot take restarts, and a program that no longer compiles is refused.
use crate::reload::Rung;
use crate::reload_async_tests::{in_child, live_app, LIVE_UNIT};

/// A module whose items are in part an included file's (`include!` at item position: PARTS).
const INCLUDER: &str = r#"
pub mod parts {
    include!("parts.rs");
    pub fn base() -> u64 { 1 }
}

pub fn part(out: &mut u64) {
    *out = parts::base() + parts::add();
}
"#;
const PARTS: &str = "pub fn add() -> u64 { 2 }\n";

const LIB: &str = r#"mod other;
pub use other::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub static LEVEL: Mutex<u64> = Mutex::new(0);
pub fn level(out: &mut u64) {
    let mut l = LEVEL.lock().unwrap();
    *l += 1;
    *out = *l as u64;
}

pub fn sig(out: &mut u64) {
    *out = helper(1);
}

fn helper(x: u64) -> u64 {
    x + 10
}

pub struct Unused;
impl Unused {
    pub fn dead(&self) -> u64 { 1 }
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Gone { n: u64 }
impl Gone {
    pub fn get(&self) -> u64 { self.n + 5 }
}

pub fn uses_gone(out: &mut u64) {
    let g = Gone::default();
    let h = g.clone();
    *out = h.get() + if g == h { 1 } else { 0 };
}

#[derive(PartialEq)]
pub struct Pt(pub u64);

pub static DROPS: AtomicU64 = AtomicU64::new(0);
pub struct Noisy;
impl Drop for Noisy {
    fn drop(&mut self) { DROPS.fetch_add(1, Ordering::Relaxed); }
}

pub fn drops(out: &mut u64) {
    {
        let _n = Noisy;
    }
    *out = DROPS.load(Ordering::Relaxed);
}

pub fn cfg_let(out: &mut u64) {
    *out = match *out {
        0 => {
            let mut v = vec![1u64];
            #[cfg(feature = "absent")]
            v.push(2);
            v.len() as u64
        }
        _ => 0,
    };
}

pub fn tls(out: &mut u64) {
    *out = 1;
}
"#;

/// A file the edits do not touch: it reaches `Pt`'s `PartialEq` impl through `==` only.
const OTHER: &str = r#"pub fn same(out: &mut u64) {
    *out = if crate::Pt(1) == crate::Pt(1) { 1 } else { 2 };
}

fn eq_of<T: PartialEq>(a: &T, b: &T) -> bool {
    a == b
}

pub fn same_gen(out: &mut u64) {
    *out = if eq_of(&crate::Pt(1), &crate::Pt(1)) { 1 } else { 2 };
}
"#;

/// (the "restart" case's) `Dog` held as a trait object
const SPEAK: &str = r#"
pub trait Speak { fn say(&self) -> u64; }
pub struct Dog;
impl Speak for Dog {
    fn say(&self) -> u64 { 3 }
}

pub fn talk(out: &mut u64) {
    let d: Box<dyn Speak> = Box::new(Dog);
    *out = d.say();
}
"#;

const SPEAK_CONST: &str = r#"
pub trait Speak { fn say(&self) -> u64; }
pub struct Dog;
impl Speak for Dog {
    fn say(&self) -> u64 { 3 }
}

static LOUD: &dyn Speak = &Dog;

pub fn talk(out: &mut u64) {
    *out = LOUD.say();
}
"#;

const HOLDER: &str = r#"pub enum Note { Thickness(u64), Other }

static mut STORED: Option<Box<dyn Fn() -> u64>> = None;

pub fn store(out: &mut u64) {
    let k = 3u64;
    let closure: Box<dyn Fn() -> u64> = Box::new(move || k + 1);
    unsafe { STORED = Some(closure); }
    *out = 1;
}

pub fn run_stored(out: &mut u64) {
    *out = unsafe { (*std::ptr::addr_of!(STORED)).as_ref().unwrap()() };
}

pub fn other(out: &mut u64) {
    let note = Note::Thickness(5);
    *out = match note { Note::Thickness(n) => n, Note::Other => 0 };
}
"#;

/// A closure's first call after a refused edit: it is lowered from the checked body of the
/// version that made it, an older one than the running text when an edit of another fn of its
/// file was applied before. A refused edit drops what was built from its own text, not that.
#[test]
fn a_refused_enum_edit_keeps_the_older_body_a_closure_needs() {
    in_child("reload_items_tests::a_refused_enum_edit_keeps_the_older_body_a_closure_needs", &["only"], |_| {
        live_app("refused-keeps-body", &[("lib.rs", HOLDER)], &["store", "run_stored", "other"], |call, edit| {
            assert_eq!(call("store"), 1, "the closure is made, not called");
            assert_eq!(call("other"), 5);
            let applied = edit("lib.rs", &[("Note::Thickness(5)", "Note::Thickness(6)")]);
            assert_eq!(applied.rung, Rung::Patch, "{:?}", applied.lines);
            assert_eq!(call("other"), 6);
            // a variant of the enum changes (running values could hold it) and the closure's
            // owner is edited with it
            let refused = edit("lib.rs", &[("Thickness", "Width"), ("k + 1", "k + 2")]);
            assert_eq!(refused.rung, Rung::Restart, "{:?}", refused.lines);
            assert_eq!(call("run_stored"), 4, "the closure runs the code of the version that made it");
            assert_eq!(call("other"), 6, "nothing of the refused edit installed");
        });
    });
}

/// Code first built after an edit calls the closures of the version it came from, also when that
/// version's bodies were parsed lazily: the stored closure first runs after an edit of another fn,
/// and the callees it hands its own closures to are built then.
#[test]
fn a_kept_closure_calls_the_closures_of_its_lazily_parsed_version() {
    in_child("reload_items_tests::a_kept_closure_calls_the_closures_of_its_lazily_parsed_version", &["only"], |_| {
        crate::parser::LAZY_AUTO.store(true, std::sync::atomic::Ordering::Relaxed);
        let lib = HOLDER.replace("let closure: Box<dyn Fn() -> u64> = Box::new(move || k + 1);",
            "let closure: Box<dyn Fn() -> u64> = Box::new(move || { let add = |x: u64| x + k; twice(&add, 1) + once(add, 100) });")
            + "fn twice<F: Fn(u64) -> u64>(f: &F, x: u64) -> u64 { f(f(x)) }\nfn once<F: FnOnce(u64) -> u64>(f: F, x: u64) -> u64 { f(x) }\n";
        live_app("kept-lazy-closures", &[("lib.rs", &lib)], &["store", "run_stored", "other"], |call, edit| {
            let up = LIVE_UNIT.load(std::sync::atomic::Ordering::Relaxed) as *mut crate::jit::Unit;
            assert!(unsafe { (*up).prog.opened_body_defs().next().is_none() && (*up).prog.has_lazy_files }, "the app's bodies are parsed lazily");
            assert_eq!(call("store"), 1, "the closure is made, not called");
            let applied = edit("lib.rs", &[("Note::Thickness(5)", "Note::Thickness(6)")]);
            assert_eq!(applied.rung, Rung::Patch, "{:?}", applied.lines);
            assert_eq!(call("run_stored"), 110, "1 + 3 + 3, and 100 + 3");
            assert_eq!(call("other"), 6);
        });
    });
}

/// A closure of a replaced version whose body is gone is no error of the program, so no edit of
/// it can resume the call: it is an internal compiler error, a failed hot load (jit.rs compile_ice,
/// tools/run/fixture/hot_fail.py), which never parks. Its one line carries what the report needs
/// (jit.rs missing_owner_facts): the owner, both versions, the bodies held, what the edit kept.
#[test]
fn a_closure_of_a_replaced_version_without_its_body_is_an_internal_error() {
    in_child("reload_items_tests::a_closure_of_a_replaced_version_without_its_body_is_an_internal_error", &["only"], |_| {
        live_app("closure-no-body", &[("lib.rs", HOLDER)], &["store", "run_stored", "other"], |call, edit| {
            assert_eq!(call("store"), 1);
            let applied = edit("lib.rs", &[("Note::Thickness(5)", "Note::Thickness(6)")]);
            assert_eq!(applied.rung, Rung::Patch, "{:?}", applied.lines);
            let up = LIVE_UNIT.load(std::sync::atomic::Ordering::Relaxed) as *mut crate::jit::Unit;
            crate::owner::call(crate::owner::Class::Program, || unsafe {
                (*up).bodies.clear();
                (*up).old_bodies.clear();
            });
            let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call("run_stored"))).unwrap_err();
            let message = failed.downcast_ref::<String>().cloned().unwrap_or_default();
            assert!(message.contains("closure parent body missing") && crate::jit::is_ice_stub_message(message.trim_start_matches("JIT call panicked: ")), "{message}");
            for fact in ["owner `", "store", "lib.rs:", "the closure's version v", "replaced by v", "owner bodies held: none", "the edit that replaced it kept this body", "owner code ", "inlined into "] {
                assert!(message.contains(fact), "{fact:?} in {message}");
            }
        });
    });
}

#[test]
fn edits_of_items_apply_live() {
    in_child("reload_items_tests::edits_of_items_apply_live", &["patch", "dyn_maker", "dyn_const", "const_reader"], |case| {
        if case == "const_reader" {
            let lib = "use std::cell::Cell;\npub use self::C as CELL_VALUE;\nmacro_rules! borrow_c { () => { &crate::CELL_VALUE } }\npub mod reader;\npub const C: Option<Cell<u32>> = None;\n";
            let reader = "use crate::C;\nuse std::cell::Cell;\npub fn r() -> &'static Option<Cell<u32>> { &C }\n";
            live_app("const-reader", &[("lib.rs", lib), ("reader.rs", reader)], &[], |_, edit| {
                let check_reader = || crate::owner::call(crate::owner::Class::Program, || {
                    let u = unsafe { &*(LIVE_UNIT.load(std::sync::atomic::Ordering::Relaxed) as *const crate::jit::Unit) };
                    let r = u.prog.defs.iter().enumerate().map(|(i, _)| crate::program::DefId(i as u32))
                        .find(|&d| u.prog.name(d) == "r" && u.prog.file_paths[u.prog.def(d).file as usize].ends_with("reader.rs")).unwrap();
                    let check = crate::check::live_lints(&u.prog, &u.tcx, &[r]);
                    assert!(check.borrows.is_empty(), "the reference to None is promotable: {:?}", check.borrows);
                });
                check_reader();
                let bad = edit("lib.rs", &[("= None;", "= Some(Cell::new(1));")]);
                assert_eq!(bad.rung, Rung::Refuse, "the const edit invalidates r's promotion: {:?}", bad.lines);
                assert!(bad.lines.iter().any(|l| l.contains("E0515") && l.contains("reader.rs:3:")), "{:?}", bad.lines);
                let fixed = edit("lib.rs", &[("= Some(Cell::new(1));", "= None;")]);
                assert_eq!(fixed.rung, Rung::Patch, "{:?}", fixed.lines);
                check_reader();
                let via_macro = edit("reader.rs", &[("&C }", "borrow_c!() }")]);
                assert_eq!(via_macro.rung, Rung::Patch, "{:?}", via_macro.lines);
                check_reader();
                let bad = edit("lib.rs", &[("= None;", "= Some(Cell::new(1));")]);
                assert_eq!(bad.rung, Rung::Refuse, "the macro reads the changed const: {:?}", bad.lines);
                assert!(bad.lines.iter().any(|l| l.contains("E0515")), "{:?}", bad.lines);
                // One save changes both files: r goes back to reading C directly.
                let up = LIVE_UNIT.load(std::sync::atomic::Ordering::Relaxed) as *mut crate::jit::Unit;
                let files = crate::owner::call(crate::owner::Class::Program, || {
                    let prog = unsafe { &(*up).prog };
                    prog.current_source_files(|p| {
                        let p = std::path::Path::new(p);
                        p.ends_with("app/src/lib.rs") || p.ends_with("app/src/reader.rs")
                    })
                });
                assert_eq!(files.len(), 2);
                for check_first in [false, true] {
                    crate::jit::CHECK_FIRST.store(check_first, std::sync::atomic::Ordering::Relaxed);
                    let edits = files.iter().map(|(path, &file)| {
                        let text = if path.ends_with("reader.rs") { reader.to_owned() } else { lib.replace("= None;", "= Some(Cell::new(1));") };
                        crate::reload::Edit { file, path: path.clone(), src: text.into_bytes() }
                    }).collect();
                    let both = unsafe { crate::reload::apply_update(up, edits) };
                    assert_eq!(both.rung, Rung::Refuse, "combined save (check_first={check_first}): {:?}", both.lines);
                    assert_eq!(both.lines.join("\n").matches("E0515").count(), 1, "check_first={check_first}: {:?}", both.lines);
                }
            });
            return;
        }
        if case == "dyn_maker" {
            let lib = format!("{LIB}{SPEAK}");
            live_app("items-dyn-maker", &[("lib.rs", &lib), ("other.rs", OTHER)], &["talk"], |call, edit| {
                assert_eq!(call("talk"), 3);
                // the trait objects of `Dog` that hold the removed impl's `say` keep their vtable
                // and its code; the code that makes them (Unit::vtable_makers: `talk`) is rebuilt
                // with the edit, which makes none
                let outcome = edit("lib.rs", &[("impl Speak for Dog {\n    fn say(&self) -> u64 { 3 }\n}\n", ""), ("let d: Box<dyn Speak> = Box::new(Dog);\n    *out = d.say();", "*out = 4;")]);
                assert_eq!(outcome.rung, Rung::Patch, "{:?}", outcome.lines);
                assert_eq!(call("talk"), 4);
            });
            return;
        }
        if case == "dyn_const" {
            let lib = format!("{LIB}{SPEAK_CONST}");
            live_app("items-dyn-const", &[("lib.rs", &lib), ("other.rs", OTHER)], &["talk"], |call, edit| {
                assert_eq!(call("talk"), 3);
                // the only trait object of `Dog` is a static's value, which the edit removes with
                // its reader: the object keeps its vtable and its code, and nothing reads it again
                let outcome = edit("lib.rs", &[("impl Speak for Dog {\n    fn say(&self) -> u64 { 3 }\n}\n", ""), ("static LOUD: &dyn Speak = &Dog;\n", ""), ("*out = LOUD.say();", "*out = 4;")]);
                assert_eq!(outcome.rung, Rung::Patch, "{:?}", outcome.lines);
                assert_eq!(call("talk"), 4);
            });
            return;
        }
        let names = ["sig", "uses_gone", "same", "same_gen", "drops", "cfg_let", "tls", "level", "part"];
        let lib = format!("{LIB}{INCLUDER}");
        live_app("items-patch", &[("lib.rs", &lib), ("other.rs", OTHER), ("parts.rs", PARTS)], &names, |call, edit| {
            let patch = |edit: &mut dyn FnMut(&str, &[(&str, &str)]) -> crate::reload::Outcome, file: &str, subs: &[(&str, &str)]| {
                let outcome = edit(file, subs);
                assert_eq!(outcome.rung, Rung::Patch, "{subs:?}: {:?}", outcome.lines);
            };
            assert_eq!((call("sig"), call("uses_gone"), call("same"), call("same_gen"), call("drops")), (11, 6, 1, 1, 1));
            // a `use` and a const in the body of a fn replaced for its new signature
            patch(&mut *edit, "lib.rs", &[("fn helper(x: u64) -> u64 {\n    x + 10\n}", "fn helper(x: u32) -> u64 {\n    use std::convert::TryFrom;\n    const K: u64 = 20;\n    u64::try_from(x).unwrap() + K\n}")]);
            assert_eq!(call("sig"), 21);
            // ... and removed with that body when it is replaced again
            patch(&mut *edit, "lib.rs", &[("fn helper(x: u32) -> u64 {\n    use std::convert::TryFrom;\n    const K: u64 = 20;\n    u64::try_from(x).unwrap() + K\n}", "fn helper(x: u64) -> u64 {\n    x + 30\n}")]);
            assert_eq!(call("sig"), 31);
            // a `use` in the body of a fn of an added impl
            patch(&mut *edit, "lib.rs", &[("*out = helper(1);", "*out = helper(1) + Fresh.val();"), ("pub struct Unused;", "pub struct Fresh;\nimpl Fresh {\n    fn val(&self) -> u64 {\n        use std::ops::Add;\n        2u64.add(3)\n    }\n}\n\npub struct Unused;")]);
            assert_eq!(call("sig"), 36);
            // an inherent impl nothing calls
            patch(&mut *edit, "lib.rs", &[("impl Unused {\n    pub fn dead(&self) -> u64 { 1 }\n}\n", "")]);
            assert_eq!(call("sig"), 36);
            // a type with its derives and impls, all removed with the code using them
            patch(&mut *edit, "lib.rs", &[
                ("#[derive(Clone, Default, Debug, PartialEq)]\npub struct Gone { n: u64 }\nimpl Gone {\n    pub fn get(&self) -> u64 { self.n + 5 }\n}\n", ""),
                ("    let g = Gone::default();\n    let h = g.clone();\n    *out = h.get() + if g == h { 1 } else { 0 };", "    *out = 77;"),
            ]);
            assert_eq!(call("uses_gone"), 77);
            // a derived impl that a file the edit does not touch reaches through `==`: that code
            // no longer compiles, and the edit is refused (before, it went on calling the old impl)
            let outcome = edit("lib.rs", &[("#[derive(PartialEq)]\npub struct Pt", "pub struct Pt")]);
            assert_eq!(outcome.rung, Rung::Refuse, "{:?}", outcome.lines);
            assert!(outcome.lines.iter().any(|l| l.contains("other.rs")), "{:?}", outcome.lines);
            assert_eq!((call("same"), call("same_gen")), (1, 1));
            // the derive replaced by an impl of its own: `==` there and in the generic code runs it
            patch(&mut *edit, "lib.rs", &[("pub struct Pt(pub u64);", "pub struct Pt(pub u64);\nimpl PartialEq for Pt {\n    fn eq(&self, o: &Self) -> bool { self.0 != o.0 }\n}")]);
            assert_eq!((call("same"), call("same_gen")), (2, 2), "the untouched callers run the new impl");
            // a `Drop` impl removed: its type is no longer dropped by it
            patch(&mut *edit, "lib.rs", &[("impl Drop for Noisy {\n    fn drop(&mut self) { DROPS.fetch_add(1, Ordering::Relaxed); }\n}\n", "")]);
            assert_eq!(call("drops"), 1, "no more drop");
            // a static keeps its running value through patches of the code that reads it, of its
            // initializer's text and of the code that writes it (a live patch seemed to empty an
            // app's static once, 11-22; none of these reproduces it)
            patch(&mut *edit, "lib.rs", &[("    *out = DROPS.load(Ordering::Relaxed);", "    *out = DROPS.load(Ordering::Relaxed) + 100;")]);
            assert_eq!(call("drops"), 101, "the patched reader reads the running value");
            patch(&mut *edit, "lib.rs", &[("AtomicU64::new(0);", "AtomicU64::new(/* drops */ 0);")]);
            assert_eq!(call("drops"), 101, "the respelled initializer does not run again");
            patch(&mut *edit, "lib.rs", &[("pub struct Noisy;\n", "pub struct Noisy;\nimpl Drop for Noisy {\n    fn drop(&mut self) { DROPS.fetch_add(10, Ordering::Relaxed); }\n}\n")]);
            assert_eq!(call("drops"), 111, "the patched writer adds onto the running value");
            // a `let` with a statement attribute in a match arm's block
            assert_eq!(call("cfg_let"), 1);
            patch(&mut *edit, "lib.rs", &[("            let mut v = vec![1u64];\n            #[cfg(feature = \"absent\")]\n            v.push(2);\n            v.len() as u64", "            let v = vec![1u64];\n            // a crate without the feature keeps the vector\n            #[cfg(feature = \"absent\")]\n            let v = { let mut v = v; v.push(2); v };\n            v.len() as u64 + 10")]);
            assert_eq!(call("cfg_let"), 11);
            // items a macro makes in a fn body
            patch(&mut *edit, "lib.rs", &[("pub fn tls(out: &mut u64) {\n    *out = 1;\n}", "pub fn tls(out: &mut u64) {\n    thread_local! { static T: std::cell::Cell<u64> = std::cell::Cell::new(5); }\n    *out = T.with(|t| t.get());\n}")]);
            assert_eq!(call("tls"), 5);
            // two items of one name in one body, or in one module, are E0428, as a fresh build
            // refuses them (such an edit applied, a lookup taking one for both): the edit is
            // refused beside the running item, the running code goes on, and the edit that names
            // the second ones apart applies. The running items keep their names through the
            // refusal: the refused second `helper` had taken it in the module, and unbound left it
            // to nothing (a later patch of `helper` never reached `sig`, which went on with the old)
            patch(&mut *edit, "lib.rs", &[("    *out = T.with(|t| t.get());", "    static ONE: u64 = 1;\n    *out = T.with(|t| t.get()) + ONE;")]);
            assert_eq!(call("tls"), 6);
            let outcome = edit("lib.rs", &[("    static ONE: u64 = 1;\n", "    static ONE: u64 = 1;\n    static ONE: u64 = 2;\n"), ("pub fn tls(", "pub static TWICE: u64 = 1;\npub static TWICE: u64 = 2;\n\npub fn tls("), ("fn helper(x: u64) -> u64 {\n    x + 30\n}\n", "fn helper(x: u64) -> u64 {\n    x + 30\n}\nfn helper(x: u64) -> u64 {\n    x + 40\n}\n")]);
            assert_eq!(outcome.rung, Rung::Refuse, "{:?}", outcome.lines);
            for name in ["ONE", "TWICE", "helper"] {
                assert!(outcome.lines.iter().any(|l| l.contains(&format!("E0428: the name `{name}` is defined multiple times"))), "{name}: {:?}", outcome.lines);
            }
            assert_eq!(call("tls"), 6, "the running code goes on");
            patch(&mut *edit, "lib.rs", &[("    static ONE: u64 = 2;\n", "    static TWO: u64 = 2;\n"), ("pub static TWICE: u64 = 2;\n", "pub static TWO: u64 = 2;\n"), ("t.get()) + ONE;", "t.get()) + ONE + TWO + TWICE;"), ("fn helper(x: u64) -> u64 {\n    x + 40\n}\n", "")]);
            assert_eq!(call("tls"), 9, "the block's TWO shadows the module's");
            assert_eq!(call("sig"), 36);
            patch(&mut *edit, "lib.rs", &[("    x + 30\n}", "    x + 50\n}")]);
            assert_eq!(call("sig"), 56, "the running `helper`'s patch reaches its caller after the refusal");
            // an included file's items are its includer's module's: its save is an edit of the
            // includer (reload.rs include_edits), judged with the includer's items. The edits above
            // moved the include's call, and the offsets of the includer's earlier versions lie in
            // other items now: a plain save patches (those items' code "included" the file, and
            // unchanged statics' initializers took the restart rung). A name the included file
            // gives twice, or one the includer's module has already, is refused. (The includer's
            // second `base` is at its line, as rustc says; an error in the included text is at the
            // include's call, where rustc says the included file's line, a fresh build alike.)
            let save_parts = |text: &str| {
                let up = LIVE_UNIT.load(std::sync::atomic::Ordering::Relaxed) as *mut crate::jit::Unit;
                let edits = crate::owner::call(crate::owner::Class::Program, || {
                    let prog = unsafe { &(*up).prog };
                    let (lib, _) = prog.current_source_files(|p| std::path::Path::new(p).ends_with("app/src/lib.rs")).into_iter().next().unwrap();
                    let parts = std::path::Path::new(&lib).with_file_name("parts.rs").to_string_lossy().into_owned();
                    std::fs::write(&parts, text).unwrap();
                    let mut edits = crate::reload::include_edits(prog, &[parts.clone()], &[]);
                    assert_eq!(edits.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), [lib.as_str()], "the includer is the edit");
                    // the saved text goes with the batch, as the watcher sends it
                    edits.push(crate::reload::Edit { file: u32::MAX, path: parts, src: text.as_bytes().to_vec() });
                    edits
                });
                unsafe { crate::reload::apply_update(up, edits) }
            };
            assert_eq!(call("part"), 3);
            let outcome = save_parts("pub fn add() -> u64 { 3 }\n");
            assert_eq!(outcome.rung, Rung::Patch, "{}: {:?}", "a plain save of the included file", outcome.lines);
            assert_eq!(call("part"), 4);
            let outcome = save_parts("pub fn add() -> u64 { 3 }\npub fn add() -> u64 { 4 }\npub fn base() -> u64 { 5 }\n");
            assert_eq!(outcome.rung, Rung::Refuse, "{:?}", outcome.lines);
            for (name, at) in [("add", ""), ("base", "lib.rs:")] {
                assert!(outcome.lines.iter().any(|l| l.contains(&format!("E0428: the name `{name}` is defined multiple times")) && l.contains(at)), "{name} at {at}: {:?}", outcome.lines);
            }
            assert_eq!(call("part"), 4, "the running code goes on");
            let outcome = save_parts("pub fn add() -> u64 { 5 }\n");
            assert_eq!(outcome.rung, Rung::Patch, "{}: {:?}", "the fixed save", outcome.lines);
            assert_eq!(call("part"), 6, "the fixed save applies");
            // Qualifying the type keeps the stored value. A different element type needs a restart.
            assert_eq!(call("level"), 1);
            assert_eq!(call("level"), 2);
            patch(&mut *edit, "lib.rs", &[("pub static LEVEL: Mutex<u64>", "pub static LEVEL: std::sync::Mutex<u64>")]);
            assert_eq!(call("level"), 3);
            let outcome = edit("lib.rs", &[("std::sync::Mutex<u64> = Mutex::new(0)", "std::sync::Mutex<u32> = Mutex::new(0)")]);
            assert_eq!(outcome.rung, Rung::Restart, "{:?}", outcome.lines);
            assert!(outcome.lines.iter().any(|line| line.contains("changed its type from")), "{:?}", outcome.lines);
            assert_eq!(call("level"), 4);
        });
    });
}

/// An import only the items inside a fn body use (a struct and its `Drop` impl): an edit that
/// removes those inner items keeps the import, and the next removes the import too. Neither edit
/// leaves code that names it, so both patch: the old version's inner items are not checked again
/// against the new text (M83: their bodies failed with "undeclared type" after the import went).
const INNER: &str = r#"use std::time::Duration;

pub fn holds(out: &mut u64) {
    struct Guard(u64);
    impl Drop for Guard {
        fn drop(&mut self) { let _ = Duration::from_millis(self.0); }
    }
    let _g = Guard(1);
    *out = 1;
}
"#;

/// A body whose nested fn returns `impl Trait` (its opaque type, which captures the elided
/// lifetime), after an item before it in the body, and an inner block with an item of its own
/// that calls the nested fn: platform remote.rs `publish_windows`, whose edit removing such a
/// `static` stopped with an internal compiler error (rpitit.rs "collected opaque captures",
/// 11-27). The edit gives the body's block a new module and the nested fn a new def; the inner
/// block's module, carried over by its unchanged items, still looked names up in the old one.
const NESTED_OPAQUE: &str = r#"pub mod imp {
    use std::sync::OnceLock;
    pub struct Info { pub id: usize, pub title: String, pub visible: bool }
    pub fn publish(out: &mut u64) {
        static HIDDEN: OnceLock<bool> = OnceLock::new();
        let hidden = *HIDDEN.get_or_init(|| false);
        let windows: Vec<Info> = vec![Info { id: 1, title: "a".into(), visible: !hidden }];
        fn advertised(windows: &[Info]) -> impl Iterator<Item = (usize, &str)> {
            windows.iter().filter(|w| w.visible).map(|w| (w.id, w.title.as_str()))
        }
        *out = advertised(&windows).count() as u64 + 10;
        if *out > 0 {
            // an item in an inner block: the block keeps its module through the edit
            const ONE: u64 = 1;
            *out += advertised(&windows).count() as u64 * ONE;
        }
    }
}
pub fn evens(out: &mut u64) { imp::publish(out) }
"#;

#[test]
fn removed_inner_items_are_not_checked_against_the_next_edit() {
    in_child("reload_items_tests::removed_inner_items_are_not_checked_against_the_next_edit", &["two_saves", "one_save", "nested_opaque", "local_items"], |case| {
        if case == "local_items" {
            let files = [
                ("lib.rs", "mod mesh; mod meter; mod traits; mod nested; mod fields;"),
                ("mesh.rs", r#"pub fn method_arity(out: &mut u64) {
    struct Mesh { seen: u64 }
    impl Mesh {
        fn until(&mut self, mut ready: impl FnMut(&mut Self) -> bool) {
            while !ready(self) { self.seen += 1; }
        }
    }
    let mut mesh = Mesh { seen: 0 };
    mesh.until(|m| m.seen >= 1);
    mesh.until(|m| m.seen >= 3);
    *out = mesh.seen;
}"#),
                ("meter.rs", "pub fn added_method(out: &mut u64) {
    struct Meter;
    impl Meter {
        fn base(&self) -> u64 { 2 }
    }
    *out = Meter.base();
}"),
                ("traits.rs", "pub fn trait_signature(out: &mut u64) {
    trait T { fn f(&self) -> u64; }
    struct S;
    impl T for S { fn f(&self) -> u64 { 3 } }
    *out = S.f();
}"),
                ("nested.rs", "pub fn nested_signature(out: &mut u64) {
    fn count() -> u64 { 4 }
    *out = count();
}"),
                ("fields.rs", "pub fn struct_field(out: &mut u64) {
    struct Point { x: u64 }
    let p = Point { x: 5 };
    *out = p.x;
}"),
            ];
            let names = ["method_arity", "added_method", "trait_signature", "nested_signature", "struct_field"];
            live_app("inner-local-items", &files, &names, |call, edit| {
                for (kind, before) in names.into_iter().zip([3, 2, 3, 4, 5]) {
                    assert_eq!(call(kind), before, "{kind} before edit");
                }
                let patched = |kind: &str, outcome: crate::reload::Outcome, after: u64| {
                    assert_eq!(outcome.rung, Rung::Patch, "{kind}: {:?}", outcome.lines);
                    assert_eq!(call(kind), after, "{kind} after edit");
                };
                patched("method_arity", edit("mesh.rs", &[
                    ("self, mut ready", "self, what: &str, mut ready"),
                    ("self.seen += 1", "self.seen += what.len() as u64"),
                    ("until(|m| m.seen >= 1)", "until(\"go\", |m| m.seen >= 1)"),
                    ("until(|m| m.seen >= 3)", "until(\"end\", |m| m.seen >= 3)"),
                ]), 5);
                patched("added_method", edit("meter.rs", &[
                    ("fn base", "fn doubled(&self) -> u64 { self.base() * 2 }\n        fn base"),
                    ("Meter.base()", "Meter.doubled()"),
                ]), 4);
                patched("trait_signature", edit("traits.rs", &[
                    ("fn f(&self)", "fn f(&self, n: u64)"),
                    ("{ 3 }", "{ 3 + n }"),
                    ("S.f()", "S.f(4)"),
                ]), 7);
                patched("nested_signature", edit("nested.rs", &[
                    ("fn count() -> u64 { 4 }", "fn count(n: u64) -> u64 { 4 + n }"),
                    ("= count()", "= count(2)"),
                ]), 6);
                patched("struct_field", edit("fields.rs", &[
                    ("x: u64 }", "x: u64, y: u64 }"),
                    ("x: 5 }", "x: 5, y: 3 }"),
                    ("= p.x;", "= p.x + p.y;"),
                ]), 8);
            });
            return;
        }
        if case == "nested_opaque" {
            live_app("inner-opaque", &[("lib.rs", NESTED_OPAQUE)], &["evens"], |call, edit| {
                assert_eq!(call("evens"), 12);
                let outcome = edit("lib.rs", &[
                    ("        static HIDDEN: OnceLock<bool> = OnceLock::new();\n        let hidden = *HIDDEN.get_or_init(|| false);\n", ""),
                    ("visible: !hidden", "visible: true"),
                    ("+ 10;", "+ 20;"),
                ]);
                assert_eq!(outcome.rung, Rung::Patch, "an item removed before a nested fn returning impl Trait: {:?}", outcome.lines);
                assert_eq!(call("evens"), 22, "the inner block calls the edited body's nested fn");
            });
            return;
        }
        live_app("inner-items", &[("lib.rs", INNER)], &["holds"], |call, edit| {
            assert_eq!(call("holds"), 1);
            let inner = "    struct Guard(u64);\n    impl Drop for Guard {\n        fn drop(&mut self) { let _ = Duration::from_millis(self.0); }\n    }\n    let _g = Guard(1);\n    *out = 1;";
            let subs: &[(&str, &str)] = if case == "two_saves" {
                let first = edit("lib.rs", &[(inner, "    *out = 2;")]);
                assert_eq!(first.rung, Rung::Patch, "{:?}", first.lines);
                assert_eq!(call("holds"), 2);
                &[("use std::time::Duration;\n", ""), ("*out = 2;", "*out = 3;")]
            } else {
                &[(inner, "    *out = 3;"), ("use std::time::Duration;\n", "")]
            };
            let outcome = edit("lib.rs", subs);
            assert_eq!(outcome.rung, Rung::Patch, "{case}: {:?}", outcome.lines);
            assert_eq!(call("holds"), 3);
        });
    });
}

/// One file declared as two modules (`#[path]` on both) is two versions, each parsed as its
/// module: a live edit of the file reaches both (relax issue 135's shape; the edit's fan-out took
/// one version per crate, and the other module ran its old code). `module_path!()` tells the
/// versions apart: each is its own module's after the edit too.
#[test]
fn a_live_edit_of_a_file_declared_as_two_modules_reaches_both() {
    in_child("reload_items_tests::a_live_edit_of_a_file_declared_as_two_modules_reaches_both", &["only"], |_| {
        let lib = "#[path = \"shared.rs\"]\nmod first;\n#[path = \"shared.rs\"]\nmod second;\n\npub fn first_value(out: &mut u64) {\n    *out = first::value();\n}\n\npub fn second_value(out: &mut u64) {\n    *out = second::value();\n}\n";
        let shared = "pub fn value() -> u64 {\n    module_path!().len() as u64 * 10 + 1\n}\n";
        live_app("two-module-file", &[("lib.rs", lib), ("shared.rs", shared)], &["first_value", "second_value"], |call, edit| {
            assert_eq!((call("first_value"), call("second_value")), (151, 161), "live_app::first, live_app::second");
            let applied = edit("shared.rs", &[("* 10 + 1", "* 10 + 2")]);
            assert_eq!(applied.rung, Rung::Patch, "{:?}", applied.lines);
            assert_eq!((call("first_value"), call("second_value")), (152, 162), "each module runs the edit, as its own module");
        });
    });
}

const HOT_LIB: &str = r#"mod leaf; mod mid;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
pub static DROPS: AtomicU64 = AtomicU64::new(0);
pub struct Held;
impl Drop for Held {
    fn drop(&mut self) { DROPS.fetch_add(1, Ordering::Relaxed); }
}
#[makepad::bounded_loop]
pub fn run(out: &mut u64) { *out = mid::through(3); }
pub fn guarded(out: &mut u64) {
    *out = catch_unwind(AssertUnwindSafe(|| { let _h = Held; mid::through(3) })).unwrap_or(77);
}
pub fn drops(out: &mut u64) { *out = DROPS.load(Ordering::Relaxed); }
"#;
const HOT_MID: &str = "pub fn through(n: u64) -> u64 { crate::leaf::step(n) + 1 }\n";
const HOT_LEAF: &str = "pub fn step(n: u64) -> u64 {\n    n * 2\n}\n";
const HOT_LONGER: &str = "    let mut v = [0u64; 24];\n    v[(n % 24) as usize] = std::hint::black_box(n);\n    let w = [v[0] + v[3], v[1] + v[2]];\n    w[0] * 5 + w[1]\n}";

const HOT_INNER: &str = r#"mod kept;
#[makepad::bounded_loop]
pub fn run(out: &mut u64) { *out = kept::seven(); }
fn helper(n: u64) -> u64 { n * 2 }
pub fn outer(out: &mut u64) {
    #[makepad::bounded_loop]
    fn inner(n: u64) -> u64 { helper(n) }
    *out = inner(3) + 1;
}
"#;

/// A session of one body's edits keeps what no edit of it moves, and still refuses what an
/// unchanged caller forbids, checks the callers of a changed signature, rolls back and unwinds.
/// It starts over where a module loads during an edit or a fn inside a body goes.
#[test]
fn body_edits_keep_the_other_bodies_and_reach_every_dependent() {
    in_child("reload_items_tests::body_edits_keep_the_other_bodies_and_reach_every_dependent", &["effects", "signature", "rollback", "unwind", "load", "inner", "wide", "wide-load"], |case| {
        if case == "wide" {
            // More bodies than one thread makes, each with a constant its type check evaluates.
            const FNS: usize = 40;
            let mut wide = String::from("const fn len(n: usize) -> usize { n + 1 }\n");
            for i in 0..FNS { wide += &format!("pub fn f{i}(n: u64) -> u64 {{ let a = [n; len({i})]; a[0] + a.len() as u64 }}\n"); }
            let sum: Vec<String> = (0..FNS).map(|i| format!("wide::f{i}(1)")).collect();
            let lib = format!("mod wide; mod leaf;\n#[makepad::bounded_loop]\npub fn run(out: &mut u64) {{ *out = leaf::step(0) + {}; }}\n", sum.join(" + "));
            live_app("hot-wide", &[("lib.rs", &lib), ("wide.rs", &wide), ("leaf.rs", HOT_LEAF)], &["run"], |call, edit| {
                let first = edit("leaf.rs", &[("n * 2", "n + 5")]);
                assert_eq!((first.rung, call("run")), (Rung::Patch, 865), "{:?}", first.lines);
                assert!(crate::reload::effect_bodies_made() >= FNS, "the search reads every body the directive reaches");
                let endless = edit("wide.rs", &[("let a = [n; len(33)];", "let a = [n; len(33)]; loop { std::hint::black_box(n); }")]);
                assert_eq!(endless.rung, Rung::Refuse, "{:?}", endless.lines);
                assert!(endless.lines.join("\n").contains("f33"), "{:?}", endless.lines);
            });
            return;
        }
        if case == "wide-load" {
            // As above, but the constants need a file no body has looked into yet: whoever asks
            // first, the load waits until no other thread reads the program.
            const FNS: usize = 40;
            let mut wide = String::from("const fn len(n: usize) -> usize { crate::late::more(n) }\n");
            for i in 0..FNS { wide += &format!("pub fn f{i}(n: u64) -> u64 {{ let a = [n; len({i})]; a[0] + a.len() as u64 }}\n"); }
            let sum: Vec<String> = (0..FNS).map(|i| format!("wide::f{i}(1)")).collect();
            let lib = format!("mod wide; mod leaf; mod late;\npub fn run(out: &mut u64) {{ *out = leaf::step(0); }}\n#[makepad::bounded_loop]\npub fn wide_sum(out: &mut u64) {{ *out = {}; }}\n", sum.join(" + "));
            let late = "pub const fn more(n: usize) -> usize { n + 1 }\n";
            live_app("hot-wide-load", &[("lib.rs", &lib), ("wide.rs", &wide), ("leaf.rs", HOT_LEAF), ("late.rs", ""), ("late_text.rs", late)], &["run"], |call, edit| {
                use std::sync::atomic::Ordering::Relaxed;
                let up = LIVE_UNIT.load(Relaxed);
                // SAFETY: the test's own unit outlives the edits and is idle between them.
                let skipped = move || unsafe { &*(up as *const crate::jit::Unit) }.prog.skipped_files.len();
                // `late` as the lazy file selection leaves a module: declared, its text not loaded
                crate::owner::call(crate::owner::Class::Program, || {
                    let _front = crate::jit::front_write();
                    // SAFETY: the test's own unit, idle between calls, on the owner under the front's write lock.
                    let prog = unsafe { &mut (*(up as *mut crate::jit::Unit)).prog };
                    let late = (0..prog.mods.len() as u32).find(|&m| prog.def_path(prog.mods[m as usize].def).ends_with("::late")).unwrap();
                    let (krate, declared_in) = (prog.mods[late as usize].krate as usize, prog.def(prog.mods[late as usize].def).file);
                    prog.set_mod_file(late, declared_in);
                    let dir = std::path::Path::new(prog.crates[krate].root_path()).parent().unwrap();
                    prog.skipped_files.insert(late, (dir.join("late_text.rs").to_string_lossy().into_owned(), dir.join("late").to_string_lossy().into_owned(), false));
                    prog.resolve_imports_from(prog.imports.len());
                });
                assert_eq!(skipped(), 1);
                // (from here the search itself asserts that nothing writes the front beside its workers)
                relax_base::test_points::begin();
                let first = edit("leaf.rs", &[("n * 2", "n + 5")]);
                assert_eq!((first.rung, call("run")), (Rung::Patch, 5), "{:?}", first.lines);
                assert_eq!(skipped(), 0, "a body's constant loads the file");
                assert!(crate::reload::effect_bodies_made() >= FNS, "the search reads every body the directive reaches");
                // the bodies made again are the program's own: what they say is still exact
                let endless = edit("wide.rs", &[("let a = [n; len(33)];", "let a = [n; len(33)]; loop { std::hint::black_box(n); }")]);
                assert_eq!(endless.rung, Rung::Refuse, "{:?}", endless.lines);
                let text = endless.lines.join("\n");
                assert!(text.contains("unproven loop") && text.contains("f33") && !text.contains("E0"), "{text}");
            });
            return;
        }
        if case == "inner" {
            live_app("hot-inner", &[("lib.rs", HOT_INNER), ("kept.rs", "pub fn seven() -> u64 { 7 }\n")], &["run", "outer"], |call, edit| {
                use crate::reload::effect_bodies_made as made;
                let mut patched = |subs: &[(&str, &str)], outer: u64| {
                    let outcome = edit("lib.rs", subs);
                    assert_eq!(outcome.rung, Rung::Patch, "{subs:?}: {:?}", outcome.lines);
                    assert_eq!((call("run"), call("outer")), (7, outer), "{subs:?}");
                };
                patched(&[("inner(3) + 1", "inner(3) + 2")], 8);
                let all = made();
                patched(&[("inner(3) + 2", "inner(3) + 3")], 9);
                assert!(made() - all < all, "the session stands while `inner` does");
                // the loop is the removed `inner`'s to refuse, and no other fn's
                patched(&[
                    ("    #[makepad::bounded_loop]\n    fn inner(n: u64) -> u64 { helper(n) }\n    *out = inner(3) + 3;", "    *out = 5;"),
                    ("{ n * 2 }", "{ loop { std::hint::black_box(n); } }"),
                ], 5);
                patched(&[("*out = 5;", "*out = 6;")], 6);
                patched(&[("black_box(n)", "black_box(n + 1)")], 6);
            });
            return;
        }
        live_app("hot-bodies", &[("lib.rs", HOT_LIB), ("mid.rs", HOT_MID), ("leaf.rs", HOT_LEAF)], &["run", "guarded", "drops"], |call, edit| {
            use crate::reload::effect_bodies_made as made;
            assert_eq!((call("run"), call("guarded")), (7, 7));
            let first = edit("leaf.rs", &[("    n * 2\n}", HOT_LONGER)]);
            assert_eq!(first.rung, Rung::Patch, "{:?}", first.lines);
            assert_eq!((call("run"), call("guarded")), (16, 16), "the longer body");
            let all = made();
            match case {
                "effects" => {
                    assert!(all > 0, "the first edit's search reads the bodies the directive reaches");
                    let back = edit("leaf.rs", &[(HOT_LONGER, "    n * 2\n}")]);
                    assert_eq!((back.rung, call("run")), (Rung::Patch, 7), "{:?}", back.lines);
                    assert_eq!(made(), all, "no other body is read again");
                    let endless = edit("leaf.rs", &[("    n * 2\n", "    loop { std::hint::black_box(n); }\n")]);
                    assert_eq!(endless.rung, Rung::Refuse, "{:?}", endless.lines);
                    assert!(endless.lines.join("\n").contains("unproven loop"), "{:?}", endless.lines);
                    assert_eq!(call("run"), 7, "the refused body never runs");
                    let fixed = edit("leaf.rs", &[("    loop { std::hint::black_box(n); }\n", "    n * 4\n")]);
                    assert_eq!((fixed.rung, call("run")), (Rung::Patch, 13), "{:?}", fixed.lines);
                }
                "signature" => {
                    let refused = edit("leaf.rs", &[("step(n: u64)", "step(n: u64, k: u64)"), ("w[0] * 5", "w[0] * k")]);
                    assert_ne!(refused.rung, Rung::Patch, "mid.rs calls it with one argument: {:?}", refused.lines);
                    assert_eq!(call("run"), 16, "the running code stays");
                    let widened = edit("leaf.rs", &[("step(n: u64, k: u64)", "step<T: Copy>(n: T)"), (&HOT_LONGER.replace("w[0] * 5", "w[0] * k"), "    let _n = n;\n    21\n}")]);
                    assert_eq!(widened.rung, Rung::Patch, "{:?}", widened.lines);
                    assert_eq!((call("run"), call("guarded")), (22, 22), "the unchanged caller runs the new signature's code");
                }
                "rollback" => {
                    let up = LIVE_UNIT.load(std::sync::atomic::Ordering::Relaxed) as *mut crate::jit::Unit;
                    let undo = first.undo.expect("an undo record");
                    // SAFETY: the test's own unit, idle between calls.
                    unsafe { crate::reload::rollback(up, undo, "test") }.unwrap();
                    assert_eq!((call("run"), call("guarded")), (7, 7), "the body before the edit");
                    // (the test's text is still the longer body's)
                    let after = edit("leaf.rs", &[("w[0] * 5", "w[0] * 6")]);
                    assert_eq!((after.rung, call("run"), call("guarded")), (Rung::Patch, 19, 19), "{:?}", after.lines);
                    assert!(made() > all, "the rolled-back patch's session is not gone on from");
                    let all = made();
                    let next = edit("leaf.rs", &[("w[0] * 6", "w[0] * 7")]);
                    assert_eq!((next.rung, call("run")), (Rung::Patch, 22), "{:?}", next.lines);
                    assert_eq!(made(), all, "the edit after it keeps the other bodies again");
                }
                "load" => {
                    use crate::jit::Unit;
                    let up = LIVE_UNIT.load(std::sync::atomic::Ordering::Relaxed);
                    // What a load moves for every reader of the program: its collection.
                    // SAFETY: the test's own unit outlives the edits, and the epoch is atomic.
                    let load = move || { unsafe { &*(up as *const Unit) }.tcx.collect_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst); };
                    // one served while the commit waits for the front
                    let (held, is_held) = std::sync::mpsc::channel();
                    let reader = std::thread::spawn(move || {
                        let read = crate::jit::front_read("test load");
                        held.send(()).unwrap();
                        while !crate::preempt::writer_waiting() { std::thread::yield_now(); }
                        // (a job's request: the owner's wait serves no program thread's)
                        crate::owner::call(crate::owner::Class::Job, load);
                        drop(read);
                    });
                    is_held.recv().unwrap();
                    let during = edit("leaf.rs", &[("w[0] * 5", "w[0] * 6")]);
                    reader.join().unwrap();
                    assert_eq!((during.rung, call("run")), (Rung::Patch, 19), "{:?}", during.lines);
                    assert!(made() > all, "a load before the commit: the bodies are read again");
                    // one after the search, before the patch is in
                    relax_base::test_points::begin();
                    let built = relax_base::test_points::hold("patch-built", None);
                    let loader = std::thread::spawn(move || { built.wait(); load(); built.release(); });
                    let behind = edit("leaf.rs", &[("w[0] * 6", "w[0] * 7")]);
                    loader.join().unwrap();
                    assert_eq!((behind.rung, call("run")), (Rung::Patch, 22), "{:?}", behind.lines);
                    let all = made();
                    let next = edit("leaf.rs", &[("w[0] * 7", "w[0] * 8")]);
                    assert_eq!((next.rung, call("run")), (Rung::Patch, 25), "{:?}", next.lines);
                    assert!(made() > all, "a load behind the search: the next edit reads the bodies again");
                }
                "unwind" => {
                    let panics = edit("leaf.rs", &[("    w[0] * 5 + w[1]\n", "    let _h = crate::Held;\n    if w[0] == 3 { panic!(\"patched\") }\n    w[1]\n")]);
                    // (the panic breaks no directive: `bounded_loop` alone)
                    assert_eq!(panics.rung, Rung::Patch, "{:?}", panics.lines);
                    assert_eq!((call("guarded"), call("drops")), (77, 2 + 2), "both frames' values drop on the way out");
                }
                _ => unreachable!(),
            }
        });
    });
}
