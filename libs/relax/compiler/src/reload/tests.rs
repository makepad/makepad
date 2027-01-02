//! The unit tests of reload.rs and its submodules (compiled under `cargo test` only).

use super::*;

/// A test target of `makepad test` restarted in place stays one: its next process gets
/// RELAX_TEST_PACKAGE (taken out of the environment at its start), so a filter that matches
/// nothing still exits NO_TESTS_EXIT there; a run that is no such target hands none on.
#[cfg(test)]
#[test]
fn a_restarted_test_target_stays_a_test_target() {
    isolated_test!(a_restarted_test_target_stays_a_test_target);
    let carried = |next: &[(&'static str, Option<std::ffi::OsString>)]| next.iter().find(|(k, _)| *k == makepad_remote::hot::TEST_PACKAGE_ENV).map(|(_, v)| v.clone());
    crate::harness::set_test_package(true);
    assert_eq!(carried(&next_run_env(None).unwrap()), Some(Some("1".into())), "a test target's restart carries the name");
    crate::harness::set_test_package(false);
    assert_eq!(carried(&next_run_env(None).unwrap()), Some(None), "any other run's restart takes it out");
}

#[cfg(all(test, unix))]
#[test]
fn a_restarts_state_file_is_made_new_never_through_a_link() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("relax-state-file-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("target");
    std::fs::write(&target, b"keep").unwrap();
    let link = dir.join("state-link");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(write_new_private(&link, b"state").is_err(), "a link at the path is refused");
    assert_eq!(std::fs::read(&target).unwrap(), b"keep", "the link's target is untouched");
    assert!(write_new_private(&target, b"state").is_err(), "a file at the path is refused");
    let fresh = dir.join("state-fresh");
    let _ = std::fs::remove_file(&fresh);
    write_new_private(&fresh, b"state").unwrap();
    assert_eq!(std::fs::read(&fresh).unwrap(), b"state");
    assert_eq!(std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777, 0o600);
    for f in [&fresh, &link, &target] {
        let _ = std::fs::remove_file(f);
    }
    let _ = std::fs::remove_dir(&dir);
    // the restart's own: in this user's 0700 directory, 0600
    let state = restart_state_file(b"state").unwrap();
    let own = makepad_remote::carrier::unix::socket_dir();
    assert_eq!(state.parent(), Some(own.as_path()));
    assert_eq!(std::fs::metadata(&own).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(&state).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read(&state).unwrap(), b"state");
    std::fs::remove_file(&state).unwrap();
}

/// A restart that waited out the run's boot and has no state of its own hands on the state the
/// run was started with (a relaunch 3 s after a restart with the app's state dropped it): read
/// by the domain's load already, it goes in a file of its own again. A restart's own state stays.
#[cfg(all(test, unix))]
#[test]
fn a_run_ended_in_its_boot_hands_on_the_state_it_was_started_with() {
    isolated_test!(a_run_ended_in_its_boot_hands_on_the_state_it_was_started_with);
    *DOMAIN_RESTORED.lock().unwrap_or_else(|e| e.into_inner()) = Some("tick 41".into());
    let mut next = vec![("RELAX_JIT_RECOVERY", None), ("RELAX_RESTORE", None)];
    carry_restore(&mut next);
    let carried = next[1].1.clone().expect("the state the run was started with goes on");
    assert_eq!(std::fs::read_to_string(&carried).unwrap(), "tick 41");
    assert_eq!(next[0].1, None, "only the state is handed on");
    std::fs::remove_file(&carried).unwrap();
    let own = std::ffi::OsString::from("its own state");
    let mut next = vec![("RELAX_RESTORE", Some(own.clone()))];
    carry_restore(&mut next);
    assert_eq!(next[0].1, Some(own), "a restart with a state of its own hands that on");
}

#[cfg(test)]
mod live_edit_tests {
    /// Whether a compile error's call parks for a live edit is the watcher's own rule (own_source)
    /// on the place's path, its line and column split off from the right (a Windows path keeps its
    /// drive colon); a place that is not path:line:col parks.
    #[test]
    fn a_compile_error_parks_only_where_a_live_edit_reaches() {
        use super::live_edit_reaches as reaches;
        assert!(reaches("/w/app/src/main.rs:3:5"), "the program's own source parks");
        assert!(reaches(r"C:\w\app\src\main.rs:3:5"), "a Windows path keeps its drive colon");
        assert!(!reaches("/w/.cargo/registry/src/index-0/dep-0.1.0/src/lib.rs:10:1"), "a registry dependency stops");
        assert!(!reaches("/w/.cargo/git/checkouts/dep-0/abc/src/lib.rs:1:1"), "a git dependency stops");
        assert!(reaches("source position unknown") && reaches(""), "an unknown place parks");
        assert!(reaches("/w/.cargo/registry/src/lib.rs:x:1"), "a place without its numbers is unknown, and parks");
        assert!(!super::own_source("/s/std/core/src/lib.rs", "/s/std"), "std stops");
    }
}

#[cfg(test)]
mod round32_tests {
    use super::*;

    #[test]
    fn enum_reload_snapshots() {
        const CHILD: &str = "RELAX_ENUM_RELOAD_CASE";
        let Ok(case) = std::env::var(CHILD) else {
            for case in ["same", "changed", "order", "removed", "reordered", "added", "larger", "named", "executable", "callee", "named_code", "unrelated", "unused_panic", "panic_callee"] {
                let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "reload::tests::round32_tests::enum_reload_snapshots", "--nocapture", "--test-threads=1"])
                    .env(CHILD, case).env("RELAX_CTFE", "0").env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
                assert!(output.status.success(), "{case}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            }
            return;
        };
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        crate::borrowck::lazy::disable_gandalf();
        let (old, new, accept) = match case.as_str() {
            "same" => ("enum E { A = 1, B }", "enum E { A = 1 + 0, B }", true),
            // the running values keep their tags (AdtT::tag_pin) and read the new numbers
            "changed" => ("enum E { A = 1, B }", "enum E { A = 2, B }", true),
            // ... unless the running variants' numbers change their order (a derived `Ord`)
            "order" => ("enum E { A = 1, B = 2 }", "enum E { A = 3, B = 2 }", false),
            "removed" => ("enum E { A = 1, B }", "enum E { A = 1 }", false),
            "reordered" => ("enum E { A = 1, B }", "enum E { B = 1, A }", false),
            "added" => ("enum E { A = 1, B }", "enum E { A = 1, B, C }", true),
            // no value of E is left (no static holds one): it takes rustc's larger layout, its
            // users rebuilt (a held one restarts: lazy_reload_tests, the enums case)
            "larger" => ("enum E { A, B }", "enum E { A, B, C([u64; 4]) }", true),
            "named" => ("const N: isize = 1; enum E { A = N, B }", "const N: isize = 2; enum E { A = N, B }", false),
            "executable" => ("const fn d() -> isize { 1 } enum E { A = d(), B }", "const fn d() -> isize { 1 } enum E { A = d() + 1, B }", false),
            "callee" => ("const fn d() -> isize { 1 } enum E { A = d(), B }", "const fn d() -> isize { 2 } enum E { A = d(), B }", false),
            // RELOAD': a named const computed by code is a dependency of the discriminant
            "named_code" => ("const fn d() -> isize { 1 } const N: isize = d(); enum E { A = N, B }", "const fn d() -> isize { 2 } const N: isize = d(); enum E { A = N, B }", false),
            // RELOAD': an edit outside the discriminant's dependencies keeps its value, unevaluated
            "unrelated" => ("const fn d() -> isize { 1 } fn g() -> isize { 5 } enum E { A = d(), B }", "const fn d() -> isize { 1 } fn g() -> isize { 6 } enum E { A = d(), B }", true),
            // relax issue 137: a panic path the initializer did not take is no dependency (core's
            // panic code makes an indirect call), so an unrelated edit still patches ...
            "unused_panic" => ("const fn d(x: isize) -> isize { if x > 0 { return x; } panic!(\"no size\") } fn g() -> isize { 5 } enum E { A = d(1), B }",
                "const fn d(x: isize) -> isize { if x > 0 { return x; } panic!(\"no size\") } fn g() -> isize { 6 } enum E { A = d(1), B }", true),
            // ... and an edit of the code that computed the value still restarts
            "panic_callee" => ("const fn d(x: isize) -> isize { if x > 0 { return x; } panic!(\"no size\") } enum E { A = d(1), B }",
                "const fn d(x: isize) -> isize { if x > 0 { return x + 1; } panic!(\"no size\") } enum E { A = d(1), B }", false),
            _ => unreachable!(),
        };
        let path = std::env::temp_dir().join(format!("relax-enum-reload-{}.rs", std::process::id()));
        std::fs::write(&path, old).unwrap();
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        let session = std::sync::Arc::new(session);
        let (prog, core, krate) = crate::load_with_std(&session, path.to_str().unwrap(), "enum_reload", false).unwrap();
        let def = prog.defs.iter().enumerate().find_map(|(i, d)| (d.krate == krate && d.kind == DefKind::Enum).then_some(DefId(i as u32))).unwrap();
        let file = prog.def(def).file;
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        crate::layout::set_root_crate(krate);
        crate::layout::LIVE_SESSION.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut unit = Unit::new(prog, tcx, core);
        let up = &mut *unit as *mut Unit;
        let values = |u: &Unit| u.tcx.adts[&def].discriminants(&u.tcx, &u.prog).into_iter().map(|(_, d)| d.val).collect::<Vec<_>>();
        let before = values(&unit);
        let executable = matches!(case.as_str(), "executable" | "callee" | "named_code" | "unrelated" | "unused_panic" | "panic_callee");
        if executable { assert!(unit.stats.ctfe_code > 0, "the initializer must have run through JIT"); }
        let runs = unit.stats.ctfe_code;
        assert_eq!(before, if case == "larger" { vec![0, 1] } else { vec![1, 2] });
        let ty = unit.tcx.tys.intern(crate::types::TyKind::Adt(def, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY));
        let layout = unit.layout_of(ty).clone();
        let outcome = unsafe { apply(up, vec![Edit { file, path: path.to_string_lossy().into_owned(), src: new.as_bytes().to_vec() }]) };
        assert_eq!(outcome.rung, if accept { Rung::Patch } else { Rung::Restart },
            "{case}: {:?}; queried values after transaction: {:?}", outcome.lines, values(&unit));
        assert_eq!(unit.stats.ctfe_code, runs, "{case}: the transaction must not run an initializer");
        if accept {
            assert_eq!(&values(&unit)[..2], if case == "changed" { vec![2, 3] } else { before.clone() });
            unsafe { rollback(up, outcome.undo.unwrap(), "test") }.unwrap();
        }
        assert_eq!(values(&unit), before, "running values restored");
        assert_eq!(unit.layout_of(ty).size, layout.size);
        assert_eq!(unit.tcx.adts[&def].variants.len(), 2);
        // A second edit after refusal/rollback must still compare to the original text.
        let outcome = unsafe { apply(up, vec![Edit { file: unit.prog.def(def).file, path: path.to_string_lossy().into_owned(), src: old.as_bytes().to_vec() }]) };
        assert_eq!(outcome.rung, Rung::Patch, "{:?}", outcome.lines);
        std::mem::forget(unit);
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod use_edit_tests {
    use super::*;

    /// Editing a `use` of a same-module enum / fn (the imported def's scope is the module itself)
    /// takes its old bindings out: no E0252 against its own earlier binding, and the edit patches.
    #[test]
    fn editing_a_use_of_a_same_module_item_patches() {
        const CHILD: &str = "RELAX_USE_EDIT_CASE";
        let Ok(case) = std::env::var(CHILD) else {
            for case in ["enum_variants", "fn_rename", "use_in_closure", "closure_added"] {
                let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "reload::tests::use_edit_tests::editing_a_use_of_a_same_module_item_patches", "--nocapture", "--test-threads=1"])
                    .env(CHILD, case).env("RELAX_CTFE", "0").env("RELAX_CACHE", "off").env("RELAX_GANDALF", "0"));
                assert!(output.status.success(), "{case}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            }
            return;
        };
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        crate::borrowck::lazy::disable_gandalf();
        let (old, new) = match case.as_str() {
            "enum_variants" => (
                "enum M { A, B }\nuse M::{A, B};\nfn main() { let _ = (A, B); }\n",
                "enum M { A, B }\nuse M::{B, A};\nfn main() { let _ = (A, B); }\n"),
            // a `use` and a fn added inside a closure body (LIVEDEBUG2: their defs were never
            // collected, so the declaration table the borrow checker reads stopped short of them)
            // a body edit that adds a closure: def_collector gives it a def at the commit
            "closure_added" => (
                "fn main() { let _ = 1u32; }\n",
                "fn main() { let f = || 2u32; let g = move |x: u32| x + f(); let _ = g(1); }\n"),
            "use_in_closure" => (
                "mod m { pub fn g() -> u32 { 1 } }\nfn main() { let f = || 1u32; let _ = f(); }\n",
                "mod m { pub fn g() -> u32 { 1 } }\nfn main() { let f = || { use self::m::g as h; fn k() -> u32 { 2 } h() + k() }; let _ = f(); }\n"),
            _ => (
                "fn f() {}\nuse self::f as g;\nfn main() { g(); }\n",
                "fn f() {}\nuse self::f as g;\nfn main() { g(); g(); }\n"),
        };
        let path = std::env::temp_dir().join(format!("relax-use-edit-{}-{}.rs", case, std::process::id()));
        std::fs::write(&path, old).unwrap();
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        let session = std::sync::Arc::new(session);
        let (prog, core, krate) = crate::load_with_std(&session, path.to_str().unwrap(), "use_edit", false).unwrap();
        let file = prog.defs.iter().find(|d| d.krate == krate && d.kind == DefKind::Fn).map(|d| d.file).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        // the declaration table exists before the edit (as in a running app)
        let main = (0..prog.defs.len() as u32).map(DefId).find(|d| prog.def(*d).krate == krate && prog.name(*d) == "main").unwrap();
        let _ = tcx.generic_indices_of(&prog, main);
        crate::layout::set_root_crate(krate);
        crate::layout::LIVE_SESSION.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut unit = Unit::new(prog, tcx, core);
        let up = &mut *unit as *mut Unit;
        let outcome = unsafe { apply(up, vec![Edit { file, path: path.to_string_lossy().into_owned(), src: new.as_bytes().to_vec() }]) };
        assert_eq!(outcome.rung, Rung::Patch, "{case}: {:?}", outcome.lines);
        if case == "use_in_closure" {
            // the body's new fn `k` has a def
            assert!((0..unit.prog.defs.len() as u32).map(DefId).any(|d| unit.prog.def(d).krate == krate && unit.prog.name(d) == "k"), "k collected");
        }
        if case == "use_in_closure" || case == "closure_added" {
            // every def of the crate, the edit's new ones too, has its declarations (the borrow
            // checker of the edited fn asks for its closures')
            for d in (0..unit.prog.defs.len() as u32).map(DefId).filter(|d| unit.prog.def(*d).krate == krate) {
                let _ = unit.tcx.generic_indices_of(&unit.prog, d);
            }
        }
        std::mem::forget(unit);
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod moved_type_tests {
    use super::*;

    /// A type moved out of a file whose kept fn still names it, now through a `use` (an image
    /// decoder moved to a crate of its own, 11-08): `read`, the fn's signature was asked before
    /// the edit; `built`, code for the fn exists. The edit's outcome and lines.
    fn move_type(name: &str, read: bool, built: bool) -> (Rung, Vec<String>) {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        crate::borrowck::lazy::disable_gandalf();
        let old = "pub struct Pic { pub w: u32 }\npub fn width<'a>(p: &'a Pic) -> &'a u32 { &p.w }\nfn main() { let p = Pic { w: 1 }; let _ = *width(&p); }\n";
        let new = "mod decode { pub struct Pic { pub w: u32 } }\nuse decode::Pic;\npub fn width<'a>(p: &'a Pic) -> &'a u32 { &p.w }\nfn main() { let p = Pic { w: 2 }; let _ = *width(&p); }\n";
        let path = std::env::temp_dir().join(format!("relax-moved-type-{}-{}.rs", name, std::process::id()));
        std::fs::write(&path, old).unwrap();
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        let session = std::sync::Arc::new(session);
        let (prog, core, krate) = crate::load_with_std(&session, path.to_str().unwrap(), "moved_type", false).unwrap();
        let file = prog.defs.iter().find(|d| d.krate == krate && d.kind == DefKind::Fn).map(|d| d.file).unwrap();
        let width = (0..prog.defs.len() as u32).map(DefId).find(|d| prog.def(*d).krate == krate && prog.name(*d) == "width").unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        if read {
            assert!(tcx.fn_sig(&prog, width).is_some());
        }
        crate::layout::set_root_crate(krate);
        crate::layout::LIVE_SESSION.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut unit = Unit::new(prog, tcx, core);
        if built {
            unit.fn_id(FnKey::Inst(width, Vec::new()));
        }
        let up = &mut *unit as *mut Unit;
        let outcome = unsafe { apply(up, vec![Edit { file, path: path.to_string_lossy().into_owned(), src: new.as_bytes().to_vec() }]) };
        assert!(!outcome.lines.iter().any(|l| l.contains("internal compiler error")), "{:?}", outcome.lines);
        if outcome.rung == Rung::Patch {
            // the kept fn is declared with the moved type, as a fresh build declares it
            let param = unit.tcx.fn_sig(&unit.prog, width).unwrap().params(&unit.tcx.tys)[0];
            let moved = (0..unit.prog.defs.len() as u32).map(DefId).find(|d| unit.prog.def(*d).krate == krate && unit.prog.def_path(*d).ends_with("decode::Pic")).unwrap();
            assert!(ty_names_def(&unit, param, &[moved], 0), "width takes the moved type");
        } else {
            // nothing installed: the running declaration is back, the type before the move
            let param = unit.tcx.fn_sig(&unit.prog, width).unwrap().params(&unit.tcx.tys)[0];
            let running = (0..unit.prog.defs.len() as u32).map(DefId).find(|d| unit.prog.def(*d).krate == krate && unit.prog.def(*d).kind == DefKind::Struct && !unit.prog.def_path(*d).contains("decode")).unwrap();
            assert!(ty_names_def(&unit, param, &[running], 0), "width takes the running type again");
        }
        std::mem::forget(unit);
        std::fs::remove_file(path).unwrap();
        (outcome.rung, outcome.lines)
    }

    /// The edit's check of the declarations naming the removed type reads the kept fn's signature
    /// in the file's new version; with a lifetime in it, that resolves the fn's bound variables,
    /// which read the new version's file input. It must exist by then: the edit stopped with an
    /// internal compiler error (a missing query input), and the program it left half-made failed
    /// later compiles the same way.
    #[test]
    fn moving_a_type_its_lifetime_signatures_name_patches() {
        isolated_test!(moving_a_type_its_lifetime_signatures_name_patches);
        let (rung, lines) = move_type("unread", false, false);
        assert_eq!(rung, Rung::Patch, "{lines:?}");
    }

    /// A signature collected before the edit names the removed type, though the name means the
    /// moved one now: no E0425 for the name and no E0308 at the call. With no code built for the
    /// fn, it is declared again and the edit patches.
    #[test]
    fn a_signature_read_before_a_type_moved_is_declared_again() {
        isolated_test!(a_signature_read_before_a_type_moved_is_declared_again);
        let (rung, lines) = move_type("read", true, false);
        assert_eq!(rung, Rung::Patch, "{lines:?}");
    }

    /// The same with code built for the fn: built against the old declaration, it is not
    /// rebuilt live, so the edit asks for a restart (and refuses nothing).
    #[test]
    fn a_type_moved_under_built_code_asks_for_a_restart() {
        isolated_test!(a_type_moved_under_built_code_asks_for_a_restart);
        let (rung, lines) = move_type("built", true, true);
        assert_eq!(rung, Rung::Restart, "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("names `Pic`, which this edit moves")), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("E0425") || l.contains("E0308")), "{lines:?}");
    }
}

#[cfg(test)]
mod folder_mount_watch_tests {
    use super::*;

    /// A shared workspace's file (a folder mount, vfs.rs SHARE) is a disk file under another name:
    /// a live round stamps it from the disk file as it changes, with no walk of an edits folder,
    /// and only a store's file has an edits ledger. (Taken for a store's file, it was stamped
    /// through a walk of the edits folder, the whole checkout with its `target/` in the first
    /// shape of the port, and a polled round never looked at it.)
    #[test]
    fn a_shared_checkouts_file_is_stamped_where_it_is_on_disk() {
        let dir = std::env::temp_dir().join(format!("relax-folder-watch-{}", std::process::id()));
        let checkout = dir.join("checkout");
        std::fs::create_dir_all(checkout.join("src")).unwrap();
        let main = checkout.join("src/main.rs");
        std::fs::write(&main, "fn main() {}").unwrap();
        let root = crate::vfs::normalize_path(&dir.join("vfs/share/ws").to_string_lossy());
        crate::vfs::mount_folder(&root, &checkout);
        let path = format!("{root}/src/main.rs");
        let disk = || std::fs::metadata(&main).ok().map(|m| (m.modified().unwrap(), m.len()));
        let virt = Virtual::of(&[(path.clone(), 0, None)]);
        assert_eq!(virt.is, [false], "no store file: no edits ledger");
        let look = Look::new();
        assert_eq!(look.stamp(&virt, 0, &path), disk());
        assert!(look.edits.get().is_none(), "no walk of an edits folder");
        std::fs::write(&main, "fn main() { println!(); }").unwrap();
        assert_eq!(stamp(&path), disk(), "a save moves it");
        assert!(!committed_by_ledger(std::iter::once(path.as_str())), "a checkout's save is no ledger's edit");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(stamp(&path), None, "gone with its disk file");
    }
}

#[cfg(test)]
mod watch_wait_tests {
    use super::*;

    #[test]
    fn an_inputs_ask_during_the_boot_waits_for_the_watcher() {
        isolated_test!(an_inputs_ask_during_the_boot_waits_for_the_watcher);
        assert!(input_paths(&|_| true).is_err(), "no live run: no watcher to wait for");
        // a live run that has not laid out its program yet
        crate::run::LIVE_SESSION.store(true, std::sync::atomic::Ordering::Release);
        assert!(!crate::layout::LIVE_SESSION.load(std::sync::atomic::Ordering::Acquire));
        let ask = std::thread::spawn(|| input_paths(&|_| true));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!ask.is_finished(), "the ask waits for the watcher");
        set_watch_inputs(&Inputs::default(), &[]);
        assert_eq!(ask.join().unwrap(), Ok(Vec::new()));
    }

    /// A watcher that panicked reports the recovery it asked for while the restart is pending.
    /// A restart in place ends the run first: the watcher leaves with it, and the run's end finds
    /// no thread of it left. (It waited on, out of the run's reach: the end left it behind with
    /// the unit, and it watched that ended unit again once the next run's restore completed the
    /// recovery -- a fault outside JIT code, not contained, in a live app session.)
    #[test]
    fn a_watcher_awaiting_its_recovery_leaves_with_the_run() {
        isolated_test!(a_watcher_awaiting_its_recovery_leaves_with_the_run);
        // (its own home: the record is no record for this machine's ledger)
        let home = std::env::temp_dir().join(format!("relax-await-recovery-{}", std::process::id()));
        std::env::set_var("MAKEPAD_HOME", &home);
        crate::hot_failure::enable();
        assert!(crate::hot_failure::failed(makepad_remote::hot::Outcome::Panic, &["the live watcher panicked: test".to_string()], None));
        assert!(crate::hot_failure::recovering());
        let watcher = crate::run_threads::spawn("run-live", await_recovery).unwrap();
        // the recovery stays pending: its restart's next run never comes in this test
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!watcher.is_finished(), "the watcher reports the pending recovery");
        let stayed = crate::run_threads::end_all(std::time::Duration::from_secs(10));
        assert!(stayed.is_empty(), "the run's end left its watcher behind: {stayed:?}");
        assert!(!watcher.join().unwrap(), "the run ended: the watcher does not watch again");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A live edit that fails (here an internal compiler error applying it) leaves the app running
    /// its code: the restart that applies the edit is offered and waits for the person, it is not
    /// started. (A landing reached the person's running app, applying it panicked, and the
    /// recovery restarted the app in place on its own.)
    #[test]
    fn a_failed_edit_offers_its_restart_and_the_run_goes_on() {
        isolated_test!(a_failed_edit_offers_its_restart_and_the_run_goes_on);
        let home = std::env::temp_dir().join(format!("relax-failed-edit-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("MAKEPAD_HOME", &home);
        std::env::set_var("RELAX_LIVE_LOG", home.join("live.jsonl"));
        crate::hot_failure::enable();
        let why = "internal compiler error applying the edit: test -- Relax bug, report it".to_string();
        recover_hot_failure(makepad_remote::hot::Outcome::Panic, std::slice::from_ref(&why), None);
        assert!(restart_pending().contains(&why), "the restart is offered: {:?}", restart_pending());
        assert!(!RESTART_CONFIRMED.load(Ordering::SeqCst), "nobody took the offer: no restart is under way");
        assert!(!RESTART_REQUESTED.load(Ordering::SeqCst), "the app is not asked to restart");
        assert!(!crate::run_threads::ending(), "the run goes on");
        assert!(crate::hot_failure::recovering(), "the recovery waits for the restart the person takes");
        let log = std::fs::read_to_string(home.join("live.jsonl")).unwrap_or_default();
        assert!(log.contains("\"event\":\"restart_offered\""), "the offer is in the live log (the WM's toast): {log}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Every `session relaunch` says who asked, a repeat too: the run window's click or key, or
    /// the inspect client's process, which the command's connection names (this test's own, here).
    #[test]
    fn a_relaunch_says_who_asked() {
        let why = "the Splash VM changed";
        assert_eq!(relaunch_line("a click on the ring's dot (Update ready)", why, false, false), "relax live: session relaunch, asked by a click on the ring's dot (Update ready): the Splash VM changed");
        assert_eq!(relaunch_line("the R key in the run window", "", true, false), "relax live: session relaunch, asked by the R key in the run window again: the restart is on its way (nothing waits)");
        // `anyway=1` (devhub's --anyway): the line says the app's blockers do not hold it
        assert_eq!(relaunch_line("an agent", why, false, true), "relax live: session relaunch, asked by an agent: the Splash VM changed; anyway: the app is not asked whether it can restart now");
        // no command is answered on this thread: its asker is not known
        assert_eq!(inspect_asker(), "an inspect client whose process its connection does not name");
    }
}

#[cfg(test)]
mod removed_module_tests {
    use super::*;

    /// A running module's file gone from disk while the file that declares it stays as it was is
    /// refused as rustc's E0583 (the app keeps the module's code; a "patched (0 items)" verdict
    /// was a silent wrong patch, 11-04). The declaring file's edit in the same batch decides
    /// instead (the compile unbinds the module or reports it), and a crate root or a file the
    /// program does not run is no such module.
    #[test]
    fn a_removed_module_file_its_parent_still_declares_is_refused() {
        isolated_test!(a_removed_module_file_its_parent_still_declares_is_refused);
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let dir = std::env::temp_dir().join(format!("relax-removed-module-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("zz")).unwrap();
        std::fs::write(dir.join("main.rs"), "mod zz;\nmod leaf;\nfn main() { let _ = zz::f() + leaf::g(); }\n").unwrap();
        std::fs::write(dir.join("zz/mod.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
        std::fs::write(dir.join("leaf.rs"), "pub fn g() -> u32 { 2 }\n").unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let (prog, _, _) = crate::load_with_std(&session, dir.join("main.rs").to_str().unwrap(), "removed_module", false).unwrap();
        // (a path is spelled as the program has it: the root as given, `\` on Windows, its modules'
        // joined with `/`; the lookup is by components)
        let path = |end: &str| prog.file_paths.iter().find(|p| std::path::Path::new(p.as_str()).ends_with(end)).cloned().unwrap();
        let (main, zz, leaf) = (path("main.rs"), path("zz/mod.rs"), path("leaf.rs"));
        let none = std::collections::HashSet::new();
        let lines = undeclared_removals(&prog, &[zz.as_str(), leaf.as_str()], &none);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("error[E0583]: file not found for module `zz`") && lines[0].contains(&main), "{lines:?}");
        assert!(lines[1].starts_with("error[E0583]: file not found for module `leaf`"), "{lines:?}");
        // the declaring file is in the batch: its compile decides
        let edited: std::collections::HashSet<&str> = [main.as_str()].into_iter().collect();
        assert!(undeclared_removals(&prog, &[zz.as_str()], &edited).is_empty());
        // the crate root, and a file the program does not run
        let other = dir.join("other.rs").to_string_lossy().into_owned();
        assert!(undeclared_removals(&prog, &[main.as_str(), other.as_str()], &none).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A read of the running code (prof, mem, eval, ..) while a saved edit waits for a restart
    /// heads its answer with STALE and the edit: it measures the code from before it (a layout
    /// change measured for hours as if it ran, 11-04). A run that loads the sources clears it.
    #[test]
    fn a_read_while_an_edit_waits_for_a_restart_says_stale() {
        isolated_test!(a_read_while_an_edit_waits_for_a_restart_says_stale);
        assert_eq!(crate::inspect::stale_line(), None);
        note_restart_pending("main.rs: the layout of WorkStats changed");
        let line = crate::inspect::stale_line().unwrap();
        assert!(line.contains("STALE: 1 edit waits for a restart (main.rs: the layout of WorkStats changed)") && line.contains("\"restart_pending\":1"), "{line}");
        clear_restart_pending();
        assert_eq!(crate::inspect::stale_line(), None);
    }

    /// An edit that waits for a restart and is then reverted waits no more: the patch that finds
    /// its file back at the text that runs ends the wait, and the restart is no longer offered (a
    /// layout edit reverted in a running app stayed listed as waiting, 11-16). A wait that no
    /// file's text ends (a failed edit) stays.
    #[test]
    fn a_reverted_edit_no_longer_waits_for_a_restart() {
        isolated_test!(a_reverted_edit_no_longer_waits_for_a_restart);
        use crate::jit::{FnKey, Unit};
        crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let dir = std::env::temp_dir().join(format!("relax-reverted-wait-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let before = "pub struct Kept { pub n: u32 }\nstatic KEPT: std::sync::Mutex<Vec<Kept>> = std::sync::Mutex::new(Vec::new());\n#[inline(never)]\nfn sum() -> u32 { 2 }\npub fn value(out: &mut u32) {\n    let mut k = KEPT.lock().unwrap();\n    if k.is_empty() { k.push(Kept { n: 5 }); }\n    *out = k[0].n * 100 + sum();\n}\n";
        std::fs::write(dir.join("lib.rs"), before).unwrap();
        let lib = dir.join("lib.rs").to_string_lossy().into_owned();
        let session = std::sync::Arc::new(crate::Session::default());
        let (prog, core, krate) = crate::load_with_std(&session, &lib, "reverted_wait", false).unwrap();
        let value = prog.defs.iter().enumerate().find_map(|(i, d)| {
            let id = crate::program::DefId(i as u32);
            (d.krate == krate && prog.name(id) == "value").then_some(id)
        }).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        let entry = crate::owner::call(crate::owner::Class::Program, || { let f = u.fn_id(FnKey::Inst(value, vec![])); u.entry(f) });
        let run = || {
            let mut out = 0u32;
            unsafe { crate::jit::call_jit(up, entry, &mut out as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
            out
        };
        assert_eq!(run(), 502);
        let file = u.prog.def(value).file;
        let apply_text = |src: &str| unsafe { apply(up, vec![Edit { file, path: lib.clone(), src: src.as_bytes().to_vec() }]) };
        let failed = "internal compiler error applying an edit: test";
        note_restart_pending(failed);
        // a field added to a struct a static holds values of waits for the restart
        let held = before.replace("pub n: u32 }", "pub n: u32, pub m: u32 }").replace("Kept { n: 5 }", "Kept { n: 5, m: 1 }");
        let o = apply_text(&held);
        assert_eq!(o.rung, Rung::Restart, "{:?}", o.lines);
        edit_waits("lib.rs", std::slice::from_ref(&lib), &o);
        let waits = restart_pending();
        assert!(waits.len() == 2 && waits[1].starts_with("lib.rs: ") && waits[1].contains("struct `Kept` changed its layout"), "the edit waits for a restart beside the failed one: {waits:?}");
        assert_eq!(run(), 502, "the running code before the restart");
        // reverted: its file is back at the text that runs
        let o = apply_text(before);
        assert_eq!(o.rung, Rung::Patch, "{:?}", o.lines);
        edit_waits("lib.rs", std::slice::from_ref(&lib), &o);
        assert_eq!(restart_pending(), vec![failed.to_string()], "the reverted edit waits no more; the failed edit's wait stays");
        // held back by a patch that applies the rest (hold_back), then reverted
        let o = apply_text(&held.replace("fn sum() -> u32 { 2 }", "fn sum() -> u32 { 3 }"));
        edit_waits("lib.rs", std::slice::from_ref(&lib), &o);
        assert_eq!(restart_pending().len(), 2, "{:?} {:?}", o.rung, o.lines);
        let o = apply_text(before);
        assert_eq!(o.rung, Rung::Patch, "{:?}", o.lines);
        edit_waits("lib.rs", std::slice::from_ref(&lib), &o);
        assert_eq!(restart_pending(), vec![failed.to_string()], "a held-back item reverted waits no more");
        assert_eq!(run(), 502, "the reverted text runs");
        clear_restart_pending();
        std::mem::forget(u);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod round43_tests {
    #[test]
    fn generated_impl_identity_ignores_tokenization_whitespace() {
        isolated_test!(generated_impl_identity_ignores_tokenization_whitespace);
        let session = std::sync::Arc::new(crate::Session::default());
        let source = br#"
            struct App;
            trait AppMain { fn restart_state(); fn handle_event(); }
            impl AppMain for App {
                fn restart_state() {
                    trait RestartFieldsFallback { fn restart_fields(); }
                    impl RestartFieldsFallback for App { fn restart_fields() {} }
                }
                fn handle_event() {}
            }
            impl App { fn started() {} }
            impl App { fn stopped() {} }
        "#;
        let old = crate::parser::parse_owned(&session, source.to_vec(), 2021).unwrap();
        let mut new = crate::parser::parse_owned(&session, source.to_vec(), 2021).unwrap();
        // A hosted expansion may still be stored as text, while the running
        // version has tokens after its definition bodies have been collected.
        new.toks = Default::default();
        let (pairs, removed, added) = super::pair_items(&old, &new);
        assert!(removed.is_empty(), "removed: {:?}", removed);
        assert!(added.is_empty(), "added: {:?}", added);
        assert_eq!(pairs.len(), old.ast.items.len());
    }
}

#[cfg(test)]
mod split_operator_tests {
    #[test]
    fn token_changes_distinguish_operators_literals_and_printed_arguments() {
        let session = std::sync::Arc::new(crate::Session::default());
        let file = |expr: &str| crate::parser::parse_owned(&session, format!("fn f() {{ {expr} }}").into_bytes(), 2021).unwrap();
        let same = |a, b| {
            let (a, b) = (file(a), file(b));
            super::same_toks(&a, 0, a.src_len, &[], &b, 0, b.src_len, &[])
        };
        assert!(same("a && b", "a/* c */&&\nb"));
        assert!(!same("a && b", "a & &b"));
        assert!(!same("\"a b\"", "\"a  b\""));
        assert!(!same("\"__relax_12\"", "\"__relax_34\""));
        assert!(!same("stringify!(a+b)", "stringify!(a + b)"));
    }

    /// A save settles in the short window only where its text differs inside one fn's body: a
    /// file cut short, a signature, a const and two fns wait for the tree.
    #[test]
    fn a_save_within_one_body_is_told_from_the_rest() {
        let session = std::sync::Arc::new(crate::Session::default());
        let was = "const N: u32 = 1;\nfn a(x: u32) -> u32 {\n    x + 1\n}\nfn b(x: u32) -> u32 {\n    x + 2\n}\n";
        let old = crate::parser::parse_owned(&session, was.as_bytes().to_vec(), 2021).unwrap();
        let one = |new: &str| super::within_one_body(&old, new.as_bytes());
        assert!(one(&was.replace("x + 1", "let y = x;\n    y * 9")));
        assert!(one(&was.replace("x + 2", "3")));
        for new in [was.replace("N: u32 = 1", "N: u32 = 2"), was.replace("a(x: u32)", "a(x: u8)"), was.replace("x + ", "x * "),
            was.replace("fn b", "fn c() {}\nfn b"), String::new(), was[..30].to_string(), was[..was.len() - 30].to_string()] {
            assert!(!one(&new), "{new}");
        }
    }

    #[test]
    fn split_glued_operators_read_as_written() {
        isolated_test!(split_glued_operators_read_as_written);
        let session = std::sync::Arc::new(crate::Session::default());
        // The outer closure's closing `|` glues to the inner closure's opening `|`.
        let source = br#"
            fn a(v: &[&String], s: &String) -> bool { v.contains(&&s) }
            fn b() { let v: Vec<Vec<u8>> = Vec::new(); }
            fn c() { let f = |_: bool||| true; }
            fn d() { let r = &&mut 1; }
        "#;
        let old = crate::parser::parse_owned(&session, source.to_vec(), 2021).unwrap();
        let mut new = crate::parser::parse_owned(&session, source.to_vec(), 2021).unwrap();
        new.toks = Default::default();
        let (pairs, removed, added) = super::pair_items(&old, &new);
        assert!(removed.is_empty(), "removed: {:?}", removed);
        assert!(added.is_empty(), "added: {:?}", added);
        assert_eq!(pairs.len(), 4);
        for (i, j) in pairs {
            let (a, b) = (&old.ast.items[i as usize], &new.ast.items[j as usize]);
            let body = match &a.kind {
                crate::ast::ItemKind::Fn(_, body, _) if let Some(body) = body.get() => body,
                _ => panic!("expected parsed fn body"),
            };
            let body = old.ast.block(body);
            assert!(old.toks.iter().zip(old.toks.iter().skip(1)).any(|(prev, t)|
                t.lo >= body.lo && t.hi <= body.hi && t.lo > prev.hi && t.lo > 0
                && matches!(old.src.get(t.lo as usize - 1), Some(b'<' | b'>' | b'&' | b'|' | b'+'))), "no split in item {}", i);
            assert!(super::same_toks(&old, a.lo, a.hi, &[], &new, b.lo, b.hi, &[]), "item {} differs", i);
            let expected = match old.text(a.name) {
                "a" => "fn a(v:&[&String],s:&String)->bool{v.contains(&&s)}",
                // Joining the split generic close with the assignment would make `>>=`.
                "b" => "fn b(){let v:Vec<Vec<u8>> =Vec::new();}",
                "c" => "fn c(){let f=|_:bool|||true;}",
                "d" => "fn d(){let r=&&mut 1;}",
                name => panic!("unexpected item {name}"),
            };
            assert_eq!(super::toks_norm(&old, a.lo, a.hi, &[]), vec![expected.as_bytes().to_vec()], "item {} lost source text", i);
        }
    }
}

#[cfg(test)]
mod vtable_name_tests {
    use super::{vtable_name_types, vtable_types};

    #[test]
    fn a_stored_vtable_of_a_closure_holds_what_the_closure_captures() {
        isolated_test!(a_stored_vtable_of_a_closure_holds_what_the_closure_captures);
        use crate::{jit::FnKey, program::DefId, syms::{DataKind, SymKind}};
        let src = "pub struct Value { pub n: u32 } pub struct Other { pub n: u32 }
            pub fn host() { let v = Value { n: 1 }; let _get = move || { let whole = &v; whole.n }; }";
        let (u, _, root) = crate::domain::teardown_tests::fixture_of(src, "host");
        crate::owner::call(crate::owner::Class::Program, || {
            let named = |name: &str| (0..u.prog.defs.len() as u32).map(DefId).rfind(|&d| u.prog.name(d) == name).unwrap();
            let (host, value, other) = (named("host"), named("Value"), named("Other"));
            let expr = crate::program::closure_exprs(&u.prog, host)[0];
            let get = u.fn_id(FnKey::Closure(u.prog.def(host).file, expr, u.fn_id(FnKey::Inst(host, Vec::new()))));
            let word = u.syms.intern(SymKind::Thunk(get), u.entry(get));
            // a closure with nothing to drop: only its body says what the object is
            let table = u.data(&[0; 32], 8, DataKind::Words(vec![None, None, None, Some(word)]));
            let holds = |d| super::layouts::stored_vtable_holds(&super::layouts::Handlers::new(&u, &[d]), table);
            assert!(holds(value));
            assert!(!holds(other));
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A vtable linked from the disk cache is known by its data name only: the two types it gives
    /// (the checks of a trait's method edit find the trait objects of it by the dyn type).
    #[test]
    fn a_vtables_name_gives_its_two_types() {
        let t = |a: &str, b: &str| Some((a.to_string(), b.to_string()));
        assert_eq!(vtable_name_types("vtable:my::Foo#0123abcd:dyn core::fmt::Display#89abcdef"), t("my::Foo", "dyn core::fmt::Display"));
        assert_eq!(vtable_name_types("vtable:Vec<my::Foo>#0123abcd:dyn my::Tr<u8> + Send + Sync#89abcdef"), t("Vec<my::Foo>", "dyn my::Tr<u8> + Send + Sync"));
        assert_eq!(vtable_types("vtable:my::Foo#0123abcd:dyn my::Tr#89abcdef"), "my::Foo` as `dyn my::Tr");
        assert_eq!(vtable_name_types("const:my::K"), None);
    }
}

#[cfg(test)]
mod include_part_tests {
    use super::*;

    /// An include a chain of macros makes (`outer!` expands to `inner!`, which expands to
    /// `include_str!`) is the item's whose text holds the first call, and no other item's: the
    /// lookup follows the calls up through the expansions (`ExpIncludes`).
    #[test]
    fn an_include_through_a_chain_of_macros_is_the_calling_items() {
        isolated_test!(an_include_through_a_chain_of_macros_is_the_calling_items);
        let dir = std::env::temp_dir().join(format!("relax-include-chain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plate = dir.join("plate.txt");
        std::fs::write(&plate, "the plate").unwrap();
        let path = dir.join("main.rs");
        std::fs::write(&path, r#"
macro_rules! inner {
    ($k:literal) => { include_str!(concat!($k, ".txt")) };
}
macro_rules! outer {
    ($k:literal) => { inner!($k) };
}
pub fn plate() -> &'static str {
    outer!("plate")
}
pub fn other() -> usize {
    1
}
"#).unwrap();
        let path_text = path.to_str().unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let mut prog = Program::new(&session);
        prog.load_crate("include_chain", path_text, 2021, cfg, vec![]).unwrap();
        let item_of = |name: &str| {
            let d = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| prog.name(d) == name).unwrap();
            (prog.def(d).file, prog.def(d).item)
        };
        let (file, plate_item) = item_of("plate");
        let (_, other_item) = item_of("other");
        let pf = &prog.files[file as usize];
        let exp = ExpIncludes::of(pf, path_text);
        let named = item_includes(pf, path_text, pf.ast.item(plate_item), &exp);
        assert!(named.iter().any(|p| std::path::Path::new(p) == plate), "the calling fn includes the plate: {named:?}");
        assert_eq!(item_includes(pf, path_text, pf.ast.item(other_item), &exp), Vec::<String>::new(), "the other fn includes nothing");
        let plate_text = plate.to_str().unwrap().to_string();
        assert_eq!(include_unmatched(&prog, &[plate_text]), Vec::<String>::new(), "a save of the plate is the calling fn's");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file's lazily parsed bodies are parsed together into a part whose expansions sit past the
    /// file's text (ParsedFile::part). The include lookup reads the expansions of an item's macro
    /// calls: a part's through the part. (It sliced the file's own text there: "range start index
    /// .. out of range for slice of length .." panicked the live watcher, and an edit's apply, in
    /// an app's live sessions after a landing.)
    #[test]
    fn an_items_include_lookup_reads_its_parsed_bodys_expansions() {
        isolated_test!(an_items_include_lookup_reads_its_parsed_bodys_expansions);
        crate::parser::LAZY_AUTO.store(true, Ordering::Relaxed);
        // an expansion at the load whose text names an include (the lookup looks into expansions
        // then), and a body with built-in macros' calls (it stays lazy): a format with arguments
        // (an app's `format!("the demo {} has no {project}", self.key)`) and a concat
        let source = r#"
macro_rules! named {
    () => { pub const include_me: usize = 1; };
}
named!();
pub fn reads() -> usize {
    let said = format!("{}.{}", include_me, 2);
    concat!("do", "cs").len() + include_me + said.len()
}
"#;
        let path = std::env::temp_dir().join(format!("relax-include-part-{}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let path_text = path.to_str().unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let mut prog = Program::new(&session);
        // the format family's built-in expansion, as a live session has it with core loaded
        std::sync::Arc::make_mut(&mut prog.macros).s2_fmt = true;
        prog.load_crate("include_part", path_text, 2021, cfg.clone(), vec![]).unwrap();
        let reads = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| prog.name(d) == "reads").unwrap();
        let pf = prog.files[prog.def(reads).file as usize].clone();
        assert!(expansions_include(&pf), "the expansion at the load names an include");
        let part = pf.part(&cfg).expect("the fn's body was skipped at the load");
        let regions: Vec<(u32, u32, u32)> = part.exp_map.iter().filter(|&(a, b, _)| a < b).collect();
        assert!(regions.len() >= 2, "the body's format! and concat! expand into the part: {regions:?}");
        let mut texts = String::new();
        for &(a, b, _) in &regions {
            assert!(a as usize >= pf.src.len(), "the part's expansions sit past the file's text ({a} < {})", pf.src.len());
            texts.push_str(&String::from_utf8_lossy(&toks(&pf, a, b, &[]).concat()));
        }
        assert!(texts.contains("docs"), "the expansions' own text: {texts:?}");
        let it = pf.ast.item(prog.def(reads).item);
        assert_eq!(item_includes(&pf, path_text, it, &ExpIncludes::of(&pf, path_text)), Vec::<String>::new(), "the body includes nothing");
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod derive_reload_tests {
    use super::*;

    #[test]
    fn derive_identity_survives_successive_patches() {
        isolated_test!(derive_identity_survives_successive_patches);
        let source = r#"#![no_std]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Record { pub value: u32 }
mod nested {
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Record { pub value: u32 }
}
macro_rules! record {
    () => {
        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct Expanded { pub value: u32 }
    };
}
record!();
pub fn revision() -> u32 { 0 }
"#;
        let path = std::env::temp_dir().join(format!("relax-derive-reload-{}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let path_text = path.to_str().unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let mut prog = Program::new(&session);
        // parse_owned and a standalone load without core do not expand these derives.
        // Enable the same built-in expander that loading core enables in a live session.
        std::sync::Arc::make_mut(&mut prog.macros).s2_fmt = true;
        prog.load_crate("derive_reload", path_text, 2021, cfg.clone(), vec![]).unwrap();
        let revision = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| prog.name(d) == "revision").unwrap();
        let mut file = prog.def(revision).file;
        let first = source.replace("{ 0 }", "{ 1 }");
        // Move all expansion regions without editing any deriving item, and use the
        // installed first patch as the old version (including its expansion reuse).
        let second = format!("// an unrelated edit above the declarations\n{}", first.replace("{ 1 }", "{ 2 }"));
        for (patch, source) in [first, second].into_iter().enumerate() {
            let old = &prog.files[file as usize];
            let generated: Vec<_> = old.ast.items.iter().filter_map(|it| {
                let crate::ast::ItemKind::Impl(row) = it.kind else { return None };
                let trait_ = old.ast.row(row).trait_.get()?;
                Some(old.seg_text(*old.ast.segs(trait_.segs).last()?))
            }).collect();
            for trait_ in ["Clone", "Debug", "Default", "PartialEq"] {
                assert_eq!(generated.iter().filter(|&&name| name == trait_).count(), 3, "{trait_} must really expand");
            }
            assert!(old.ast.items.iter().any(|it| matches!(it.kind, crate::ast::ItemKind::Struct(..)) && it.lo >= old.src_len),
                "one deriving type must itself live in an expansion region");
            let (text, kept) = compose_partial(&prog, file, source.as_bytes()).unwrap();
            assert_eq!(kept, 0, "patch {patch}: unchanged derives must not retain duplicate authored items");
            let mut version = prog.parse_version(file, path_text, text).unwrap();
            let (pairs, removed, added) = pair_items(old, &version.pf);
            assert!(removed.is_empty(), "patch {patch}: removed {removed:?}");
            assert!(added.is_empty(), "patch {patch}: added {added:?}");
            assert_eq!(pairs.len(), old.ast.items.len());
            // Check the same expanded tree with text-only storage as well. Keep the
            // full tokens for classification/installation (attributes use token indices).
            let tokens = std::mem::take(&mut version.pf.toks);
            let (text_pairs, removed, added) = pair_items(old, &version.pf);
            assert!(removed.is_empty(), "patch {patch}, text view: removed {removed:?}");
            assert!(added.is_empty(), "patch {patch}, text view: added {added:?}");
            assert_eq!(pairs, text_pairs);
            version.pf.toks = tokens;
            let plan = classify(&prog, file, &version.pf, path_text, &Default::default())
                .unwrap_or_else(|why| panic!("patch {patch}: unexpected restart reasons: {why:?}"));
            assert!(plan.removed.is_empty());
            assert!(plan.added.is_empty());
            assert_eq!(plan.changes, vec![Change::Body(revision)]);
            if patch == 0 {
                // Restore the first patch's file through the warm front-image reader before
                // installing it. The second patch must pair against that representation.
                let prep = crate::program::prepare_file(&mut version.pf, &cfg);
                let used = crate::macros::MacroScope::new(prog.macros.clone()).finish();
                let meta = crate::crate_image::file_meta(path_text, "derive_reload", &version.pf, &used, &prep, false);
                let mut meta = crate::crate_image::decode(&meta).unwrap();
                let bytes = crate::front::encode(&version.pf);
                let words = Box::leak(vec![0u64; bytes.len().div_ceil(8)].into_boxed_slice());
                let image = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr() as *mut u8, bytes.len()) };
                image.copy_from_slice(&bytes);
                version.pf = crate::front::restore(&mut meta, image).unwrap();
                assert!(version.pf.toks.is_mapped());
            }
            file = prog.commit_body_version(version, &plan.pairs).unwrap();
            assert_eq!(prog.def(revision).file, file);
        }
        // A real derive removal removes its impls with their fns (a nested module's and an
        // expansion's too); apply_locked checks the code that called them.
        let old = &prog.files[file as usize];
        let removed_debug = String::from_utf8(old.src[..old.src_len as usize].to_vec()).unwrap().replace("Clone, Debug, Default", "Clone, Default");
        let version = prog.parse_version(file, path_text, removed_debug.into_bytes()).unwrap();
        let plan = classify(&prog, file, &version.pf, path_text, &Default::default()).unwrap_or_else(|why| panic!("removing Debug: {why:?}"));
        let kinds: Vec<(DefKind, &str)> = plan.removed.iter().map(|&d| (prog.def(d).kind, prog.name(d))).collect();
        assert_eq!(kinds.iter().filter(|k| k.0 == DefKind::Impl).count(), 3, "{kinds:?}");
        assert_eq!(kinds.iter().filter(|k| k.1 == "fmt").count(), 3, "{kinds:?}");
        // (and `record!`, whose text changed: its callers are expanded again)
        assert!(plan.added.is_empty() && plan.changes.iter().all(|c| matches!(c, Change::Macro(_))), "{:?} {:?}", plan.added, plan.changes);
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod round51_tests {
    use super::*;

    #[test]
    fn ctfe_relevance_uses_both_collected_versions() {
        isolated_test!(ctfe_relevance_uses_both_collected_versions);
        // rustc_resolve/src/def_collector.rs:423-448 @8d1a764: anonymous and
        // inline constants are child owners, including those nested in closures.
        let session = std::sync::Arc::new(crate::Session::default());
        for body in ["let _x = const { 3u32 };", "let _x: [u8; 3];",
            "let _x = [0u8; 3];", "let _x = || { const { 3u32 } };",
            "const N: u32 = 3;", "static N: u32 = 3;"] {
            let source = format!("#![no_std] fn owner() {{ {body} }} fn ordinary() {{ let _x = 1u32; }}");
            let path = std::env::temp_dir().join(format!("relax-r51-classify-{}.rs", std::process::id()));
            std::fs::write(&path, &source).unwrap();
            let mut prog = Program::new(&session);
            prog.load_crate("classify", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
            let owner = prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == "owner").then_some(DefId(i as u32))).unwrap();
            let ordinary = prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == "ordinary").then_some(DefId(i as u32))).unwrap();
            let mut tcx = crate::tcx::Tcx::new(); tcx.collect(&prog);
            let file = prog.def(owner).file;
            assert!(ctfe_relevant_bodies(&prog, file, &[owner]), "before: {body}");
            assert!(!ctfe_relevant_bodies(&prog, file, &[ordinary]), "unrelated owner: {body}");
            // Named items change scopes; the body-only transition below tests
            // inline/anonymous owners, whose presence must be checked on removal.
            if !body.starts_with("const N") && !body.starts_with("static N") {
                let edited = source.replace(body, "let _plain = 2u32;");
                let version = prog.parse_version(file, "classify.rs", edited.into_bytes()).unwrap();
                let pairs = pair_items(&prog.files[file as usize], &version.pf).0;
                let new = prog.commit_body_version(version, &pairs).unwrap();
                prog.lower_body_declarations(&[owner], &[new]);
                assert!(!ctfe_relevant_bodies(&prog, new, &[owner]), "removed: {body}");
                prog.revert_version(file, new, &pairs);
                assert!(ctfe_relevant_bodies(&prog, file, &[owner]), "restored: {body}");
            }
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[cfg(test)]
mod round51_token_lookup_tests {
    use crate::lexer::{T, Tok};

    #[test]
    fn first_tok_at_steps_over_interp_tokens() {
        isolated_test!(first_tok_at_steps_over_interp_tokens);
        // ordinary tokens in position order; Interp tokens carry an earlier expression span
        let mut toks = Vec::new();
        for i in 0..64u32 {
            if i % 5 == 3 { toks.push(Tok { kind: T::Interp, lo: 2, hi: 4 }); }
            toks.push(Tok { kind: T::Ident, lo: 100 + i * 10, hi: 105 + i * 10 });
        }
        for i in 0..64u32 {
            let at = super::first_tok_at(&toks, 100 + i * 10);
            assert_eq!({ toks[at].lo }, 100 + i * 10, "token {i}");
            let at = super::first_tok_at(&toks, 101 + i * 10);
            assert!(at == toks.len() || { toks[at].lo } == 110 + i * 10, "after token {i}");
        }
        assert_eq!(super::first_tok_at(&toks, 0), 0);
        assert_eq!(super::first_tok_at(&toks, 10_000), toks.len());
    }
}

#[cfg(test)]
mod round52_scope_tests {
    use super::*;

    fn named(prog: &Program, name: &str) -> DefId {
        (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|d| prog.name(*d) == name).unwrap()
    }

    /// One item edit through the declaration path apply_locked takes for a non-CTFE item
    /// edit (lead decision 52 R1): commit, added items, the crate-scoped legacy pass and
    /// scoped publication. Returns the new version, its pairs and the visible crates.
    fn item_edit(prog: &mut Program, tcx: &mut crate::tcx::Tcx, file: u32, path: &str, src: String) -> (u32, Vec<(u32, u32)>, Vec<bool>, usize) {
        let version = prog.parse_version(file, path, src.into_bytes()).unwrap();
        let plan = classify(prog, file, &version.pf, path, &Default::default()).unwrap();
        assert!(!plan.added.is_empty(), "the edit adds an item");
        let visible = crates_seeing_edit(prog, [file].into_iter());
        let new = prog.commit_version_in(version, &plan.pairs, &visible).unwrap();
        let items: Vec<(crate::ast::ItemId, Result<u32, DefId>)> = plan.added.iter().map(|&(j, at)| (crate::ast::ItemId(j), at)).collect();
        let added = prog.add_items(new, &items).unwrap();
        let lowered = crate::def_collector::lower_legacy_const_generics_in(prog, Some(&visible));
        tcx.collect_added_in(prog, &added, false, Some(&visible));
        (new, plan.pairs, visible, lowered)
    }

    #[test]
    fn round52_item_edit_reaches_only_crates_that_see_it() {
        isolated_test!(round52_item_edit_reaches_only_crates_that_see_it);
        let dir = std::env::temp_dir().join(format!("relax-r52-scope-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, src: &str| { let p = dir.join(name); std::fs::write(&p, src).unwrap(); p.to_str().unwrap().to_string() };
        let base_src = "#![no_std]\npub struct B(pub u32);\npub fn base_fn() -> u32 { B(1).0 }\n";
        let lib_src = "#![no_std]\npub fn lib_fn() -> u32 { r52_base::base_fn() + 1 }\n";
        let app_src = "#![no_std]\npub fn app_fn() -> u32 { r52_lib::lib_fn() + 2 }\n";
        let (base_path, lib_path, app_path) = (write("base.rs", base_src), write("lib.rs", lib_src), write("app.rs", app_src));
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let mut prog = Program::new(&session);
        let base = prog.load_crate("r52_base", &base_path, 2021, cfg.clone(), vec![]).unwrap();
        let base_sym = prog.syms.intern("r52_base");
        let lib = prog.load_crate("r52_lib", &lib_path, 2021, cfg.clone(), vec![(base_sym, base)]).unwrap();
        let lib_sym = prog.syms.intern("r52_lib");
        let app = prog.load_crate("r52_app", &app_path, 2021, cfg, vec![(lib_sym, lib)]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let owners = [named(&prog, "base_fn"), named(&prog, "lib_fn"), named(&prog, "app_fn")];
        let typeck = |prog: &Program, tcx: &crate::tcx::Tcx| owners.map(|d| tcx.typeck(prog, d));
        let legacy = |prog: &Program| owners.map(|d| prog.legacy_const_args[&d].clone());
        let owners_in = |prog: &Program, krate: u32| prog.legacy_const_args.keys().filter(|d| prog.def(**d).krate == krate).count();
        let file_of = |prog: &Program, krate: u32| prog.mods[prog.crates[krate as usize].root_mod as usize].file;

        // An item added in the app crate: only the app crate's owners are lowered again and
        // only its queries recompute; base (std-like) and lib (widgets-like) keep everything.
        let before = typeck(&prog, &tcx);
        let legacy_before = legacy(&prog);
        for b in &before { assert!(b.errors.is_empty(), "{:?}", b.errors); }
        let app_file = file_of(&prog, app);
        let (new, pairs, visible, lowered) = item_edit(&mut prog, &mut tcx, app_file, &app_path, format!("{app_src}pub fn app_added() -> u32 {{ 3 }}\n"));
        assert_eq!(visible, vec![false, false, true]);
        assert_eq!(lowered, owners_in(&prog, app), "the legacy pass covers the app crate's owners only");
        let legacy_after = legacy(&prog);
        assert!(std::sync::Arc::ptr_eq(&legacy_before[0], &legacy_after[0]) && std::sync::Arc::ptr_eq(&legacy_before[1], &legacy_after[1]));
        assert!(!std::sync::Arc::ptr_eq(&legacy_before[2], &legacy_after[2]));
        let after = typeck(&prog, &tcx);
        let recomputed: Vec<bool> = (0..3).map(|i| !std::sync::Arc::ptr_eq(&before[i], &after[i])).collect();
        assert_eq!(recomputed, vec![false, false, true], "only the app owner's typeck recomputes");
        for b in &after { assert!(b.errors.is_empty(), "{:?}", b.errors); }
        // the refused/rolled-back edit: the saved declaration state of the app crate returns
        prog.revert_version(app_file, new, &pairs);
        tcx.publish_declarations(Some(&visible));
        assert!(std::sync::Arc::ptr_eq(&legacy_before[2], &prog.legacy_const_args[&owners[2]]), "revert restores the scoped legacy results");
        assert!(std::sync::Arc::ptr_eq(&legacy_before[0], &prog.legacy_const_args[&owners[0]]));
        let reverted = typeck(&prog, &tcx);
        assert!(std::sync::Arc::ptr_eq(&before[0], &reverted[0]) && std::sync::Arc::ptr_eq(&before[1], &reverted[1]));

        // An item added in the lib (widget) crate reaches the app crate that depends on it.
        let before = reverted;
        let lib_file = file_of(&prog, lib);
        let (_, _, visible, lowered) = item_edit(&mut prog, &mut tcx, lib_file, &lib_path, format!("{lib_src}pub fn lib_added() -> u32 {{ 4 }}\n"));
        assert_eq!(visible, vec![false, true, true]);
        assert_eq!(lowered, owners_in(&prog, lib) + owners_in(&prog, app));
        let after = typeck(&prog, &tcx);
        let recomputed: Vec<bool> = (0..3).map(|i| !std::sync::Arc::ptr_eq(&before[i], &after[i])).collect();
        assert_eq!(recomputed, vec![false, true, true], "lib and its dependent app recompute; base keeps its result");
        for b in &after { assert!(b.errors.is_empty(), "{:?}", b.errors); }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A live edit adds a struct, a trait, trait impls, an inherent impl and a fn to a running
    /// program: the dense declaration tables (ADTs, signatures, the impl and trait tables,
    /// destructors) grow to hold them and answer for them, the rollback takes the added impls out
    /// again, and a crate collected again (its impls renumbered) keeps every other crate's impl
    /// rows at their new slots.
    #[test]
    fn reload_add_items_grows_dense_tables_cleanly() {
        isolated_test!(reload_add_items_grows_dense_tables_cleanly);
        let dir = std::env::temp_dir().join(format!("relax-dense-grow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, src: &str| { let p = dir.join(name); std::fs::write(&p, src).unwrap(); p.to_str().unwrap().to_string() };
        let base_src = "#![no_std]\n#[lang = \"sized\"] pub trait Sized {}\n#[lang = \"drop\"] pub trait Drop { fn drop(&mut self); }\npub trait Name { fn name(&self) -> u32; }\npub struct A;\nimpl Name for A { fn name(&self) -> u32 { 1 } }\npub fn base_fn() -> u32 { 0 }\n";
        let lib_src = "#![no_std]\npub struct L;\nimpl dense_base::Name for L { fn name(&self) -> u32 { 2 } }\nimpl L { pub fn get(&self) -> u32 { 5 } }\n";
        let (base_path, lib_path) = (write("base.rs", base_src), write("lib.rs", lib_src));
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let mut prog = Program::new(&session);
        let base = prog.load_crate("dense_base", &base_path, 2021, cfg.clone(), vec![]).unwrap();
        let base_sym = prog.syms.intern("dense_base");
        let lib = prog.load_crate("dense_lib", &lib_path, 2021, cfg, vec![(base_sym, base)]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let latest = |prog: &Program, name: &str, kind: DefKind| (0..prog.defs.len()).rev().map(|i| DefId(i as u32)).find(|d| prog.name(*d) == name && prog.def(*d).kind == kind).unwrap();
        let impls_of_ty = |prog: &Program, tcx: &crate::tcx::Tcx, adt: DefId| -> Vec<DefId> { prog.impls.iter().map(|im| im.def)
            .filter(|&d| tcx.impl_self(prog, d).is_some_and(|t| matches!(tcx.tys.kind(t), crate::types::TyKind::Adt(a, ..) if *a == adt))).collect() };
        let (name, rows_before) = (named(&prog, "Name"), tcx.impls.len());
        assert_eq!(tcx.trait_impls_of(&prog, name).len(), 2);

        // the edit: every table grows past its collected end
        let base_file = prog.mods[prog.crates[base as usize].root_mod as usize].file;
        let added_src = format!("{base_src}pub struct Added(pub u32);\npub trait Fresh: Name {{}}\nimpl Name for Added {{ fn name(&self) -> u32 {{ self.0 }} }}\nimpl Fresh for Added {{}}\nimpl Added {{ pub fn get(&self) -> u32 {{ self.0 }} }}\nimpl Drop for Added {{ fn drop(&mut self) {{}} }}\npub fn added_fn() -> u32 {{ 3 }}\n");
        let defs_before = prog.defs.len();
        let (new, pairs, visible, _) = item_edit(&mut prog, &mut tcx, base_file, &base_path, added_src);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let (added, fresh, added_fn) = (latest(&prog, "Added", DefKind::Struct), latest(&prog, "Fresh", DefKind::Trait), latest(&prog, "added_fn", DefKind::Fn));
        assert!(tcx.adts.get(&added).is_some_and(|a| a.variants[0].fields.len() == 1), "the new struct's ADT");
        assert!(tcx.fn_item_sig(&prog, added_fn).is_some(), "the new fn's signature");
        let added_impls = impls_of_ty(&prog, &tcx, added);
        assert_eq!((added_impls.len(), tcx.impls.len()), (4, rows_before + 4), "four impls of the new struct, each with its row");
        for &d in &added_impls { assert_eq!(tcx.impls.row(prog.def(d).sub as usize), tcx.impl_row(&prog, d), "its row by its slot"); }
        assert_eq!(tcx.impl_trait(&prog, added_impls[2]), None, "the inherent impl");
        assert_eq!(tcx.trait_closure(&prog, fresh), Some(&[fresh, name][..]), "the new trait's slot");
        assert_eq!(tcx.trait_impls_of(&prog, fresh).len(), 1);
        assert_eq!(tcx.trait_impls_of(&prog, name).len(), 3);
        let dtor = tcx.adt_destructor(added).expect("the new struct's destructor");
        assert_eq!(prog.name(dtor.did), "drop");
        assert!(tcx.typeck(&prog, added_fn).errors.is_empty(), "a query of the new fn answers");

        // the rollback: the added impls leave every list, their rows stay for code that names them
        prog.unbind_defs(&(defs_before..prog.defs.len()).map(|i| DefId(i as u32)).collect::<Vec<_>>());
        tcx.uncollect_impls(&added_impls);
        prog.revert_version(base_file, new, &pairs);
        tcx.publish_declarations(Some(&visible));
        assert_eq!((tcx.trait_impls_of(&prog, name).len(), tcx.trait_impls_of(&prog, fresh).len()), (2, 0));
        assert!(tcx.adt_destructor(added).is_none() && added_impls.iter().all(|d| tcx.refused_impls.contains(d)));
        assert!(tcx.impl_row(&prog, added_impls[0]).is_some());

        // the base crate collected again: its impls leave the program's impl list, so the lib's
        // impls are renumbered and their rows move with them
        let lib_impls = impls_of_ty(&prog, &tcx, named(&prog, "L"));
        let lib_rows: Vec<_> = lib_impls.iter().map(|&d| tcx.impl_row(&prog, d).unwrap()).collect();
        let lib_subs = |prog: &Program| lib_impls.iter().map(|&d| prog.def(d).sub).collect::<Vec<_>>();
        let subs_before = lib_subs(&prog);
        let old: Vec<DefId> = (0..prog.defs.len()).map(|i| DefId(i as u32)).filter(|&d| prog.def(d).krate == base && prog.is_live_def(d)).collect();
        let old_impls: Vec<DefId> = old.iter().copied().filter(|&d| prog.def(d).kind == DefKind::Impl).collect();
        tcx.uncollect_impls(&old_impls);
        tcx.invalidate_check(&old);
        let files = prog.current_source_module_files(|_| true).into_iter()
            .map(|(p, of)| (p, of.into_iter().filter(|f| prog.file_crate[*f as usize] == base).collect::<Vec<_>>()))
            .filter(|(_, of)| !of.is_empty()).collect();
        let defs = prog.recollect_check_crate(base, files).unwrap();
        assert!(lib_subs(&prog).iter().zip(&subs_before).all(|(a, b)| a < b), "the lib's impls moved to earlier slots: {:?} -> {:?}", subs_before, lib_subs(&prog));
        // as serve does after recollect_check_crate
        tcx.renumber_impls(&prog);
        for (&d, row) in lib_impls.iter().zip(&lib_rows) {
            assert_eq!(tcx.impl_row(&prog, d), Some(*row), "a lib impl's row at its new slot");
            assert_eq!(tcx.impls.row(prog.def(d).sub as usize), Some(*row));
        }
        // the dependent crate names the replaced trait: it leaves the impl tables before the
        // base is collected again, and is collected again before the coherence check
        let lib_defs: Vec<DefId> = (0..prog.defs.len()).map(|i| DefId(i as u32)).filter(|&d| prog.def(d).krate == lib && prog.is_live_def(d)).collect();
        tcx.uncollect_impls(&lib_impls);
        tcx.invalidate_check(&lib_defs);
        tcx.collect_check(&prog, &defs);
        let name = latest(&prog, "Name", DefKind::Trait);
        let base_impl = defs.iter().copied().find(|&d| prog.def(d).kind == DefKind::Impl && tcx.impl_trait(&prog, d) == Some(name)).expect("the recollected base's impl of Name");
        assert!(subs_before.contains(&prog.def(base_impl).sub), "the recollected impl took a slot of the lib's: {} in {:?}", prog.def(base_impl).sub, subs_before);
        assert_eq!(tcx.impl_trait_ref(&prog, base_impl, &tcx.generic_indices_of(&prog, base_impl).identity_args(&tcx.tys)).def_id, name, "the impl in a slot the lib's impl held answers for itself");
        tcx.collect_check(&prog, &lib_defs);
        // as serve does once every affected crate is collected again
        tcx.check_coherence(&prog);
        let lib_impl = lib_impls.iter().copied().find(|&d| tcx.impl_trait(&prog, d).is_some()).expect("the lib's trait impl");
        assert_eq!(tcx.impl_trait(&prog, lib_impl), Some(name), "the lib's impl names the recollected trait");
        assert_eq!(tcx.trait_impls_of(&prog, name).len(), 2, "the recollected A's impl and the lib's");
        for im in prog.impls.iter() { assert_eq!(tcx.impls.row(prog.def(im.def).sub as usize), tcx.impl_row(&prog, im.def)); }

        // Editing the lib after the compaction moves its impls to the new
        // file, leaving the base impl that occupies a former lib slot alone.
        let file = prog.mods[prog.crates[lib as usize].root_mod as usize].file;
        let version = prog.parse_version(file, &lib_path, lib_src.replace("{ 5 }", "{ 6 }").into_bytes()).unwrap();
        let plan = classify(&prog, file, &version.pf, &lib_path, &Default::default()).unwrap();
        let edited = prog.commit_body_version(version, &plan.pairs).unwrap();
        for im in prog.impls.iter() {
            let d = prog.def(im.def);
            assert_eq!((im.file, im.item.0), (d.file, d.item.0));
            if d.krate == lib { assert_eq!(im.file, edited); }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod round52_r2_tests {
    use super::*;

    /// Lead decision 52 (R2): which changed constants and statics a constant-evaluated
    /// context can read (const_contexts_mention), one item at a time.
    #[test]
    fn round52_const_context_mentions() {
        isolated_test!(round52_const_context_mentions);
        let source = r#"#![no_std]
pub const C_FN: u32 = 1;
pub const C_CONST: u32 = 2; const D: u32 = C_CONST + 1;
pub const C_LEN: usize = 3; fn uses_len() { let _a: [u8; C_LEN] = [0; 3]; }
pub const C_REPEAT: usize = 4; fn uses_repeat() { let _a = [0u8; C_REPEAT]; }
pub const C_BODY: u32 = 5; const fn cf() -> u32 { C_BODY }
pub const C_STATIC: u32 = 6; static S_FROM_CONST: u32 = C_STATIC;
pub const C_ALIAS: u32 = 7; mod m { pub use super::C_ALIAS as RENAMED; } const E: u32 = m::RENAMED;
pub const C_INLINE: u32 = 8; fn uses_inline() -> u32 { const { C_INLINE } }
macro_rules! get { () => { C_MACRO } }
pub const C_MACRO: u32 = 9; const F: u32 = get!();
pub const C_FIELD: usize = 10; struct Ga<const N: usize>; struct UsesField { _f: Ga<C_FIELD> }
pub const C_ALIAS_TY: usize = 11; type UsesAlias = Ga<C_ALIAS_TY>;
pub const C_IMPL: usize = 12; trait Tr {} impl Tr for Ga<C_IMPL> { }
pub const C_BODY_ONLY: usize = 13; impl Ga<0> { fn body_only() -> usize { C_BODY_ONLY } }
pub const C_THROUGH: usize = 14; const fn through() -> usize { C_THROUGH } struct UsesThrough { _a: [u8; through()] }
pub const C_VALUE: u32 = 15; const VALUE_READ: u32 = C_VALUE + 1; const fn value_read() -> u32 { VALUE_READ } fn reads_value() -> u32 { value_read() }
pub const C_NEW_OTHER: usize = 16; struct ViaOther(usize); impl ViaOther { const fn new() -> Self { ViaOther(C_NEW_OTHER) } } struct Unrelated; impl Unrelated { const fn new() -> Self { Unrelated } } struct UsesUnrelated { _a: [u8; { let _ = Unrelated::new(); 1 }] }
pub const C_NEW_VIA: usize = 17; struct ViaIt(usize); impl ViaIt { const fn make() -> Self { ViaIt(C_NEW_VIA) } } struct UsesViaIt { _a: [u8; { let _ = ViaIt::make(); 1 }] }
pub const C_NEW_RENAMED: usize = 18; struct ViaRen(usize); impl ViaRen { const fn build() -> Self { ViaRen(C_NEW_RENAMED) } } use ViaRen as Ren; struct UsesRen { _a: [u8; { let _ = Ren::build(); 1 }] }
pub static S_FN: [u32; 2] = [1, 2];
pub static S_ADDR: [u32; 2] = [3, 4]; static HOLDER: &[u32; 2] = &S_ADDR;
pub static S_READ: [u32; 2] = [5, 6]; const fn cf2() -> u32 { S_READ[0] }
pub static S_SIZED: usize = 2; fn ss() { let _x: [u8; S_SIZED]; }
fn ordinary() -> u32 { let _a = S_FN[0]; C_FN + S_FN[1] }
"#;
        let path = std::env::temp_dir().join(format!("relax-r52-mentions-{}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        prog.load_crate("r52_mentions", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        prog.resolve_imports();
        let named = |name: &str| (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|d| prog.name(*d) == name && matches!(prog.def(*d).kind, DefKind::Const | DefKind::Static)).unwrap();
        for (name, expected) in [("C_FN", false), ("C_CONST", true), ("C_LEN", true), ("C_REPEAT", true), ("C_BODY", true),
            ("C_STATIC", true), ("C_ALIAS", true), ("C_INLINE", true), ("C_MACRO", true),
            ("S_FN", false), ("S_ADDR", false), ("S_READ", true), ("S_SIZED", true)] {
            assert_eq!(const_contexts_mention(&prog, &[named(name)]), expected, "{name}");
        }
        assert!(const_contexts_mention(&prog, &[named("C_FN"), named("C_LEN")]), "any item of the transaction");
        for (name, expected) in [("C_FN", false), ("C_CONST", false), ("C_LEN", true), ("C_REPEAT", true), ("C_BODY", false), ("C_STATIC", false),
            ("C_FIELD", true), ("C_ALIAS_TY", true), ("C_IMPL", true), ("C_BODY_ONLY", false), ("C_THROUGH", true), ("C_VALUE", false),
            ("C_NEW_OTHER", false), ("C_NEW_VIA", true), ("C_NEW_RENAMED", true)] {
            assert_eq!(read_in_a_type(&prog, &[named(name)]), expected, "{name}: read by a type");
        }
        std::fs::remove_file(path).unwrap();
    }

    /// R2 (a): literal initializers fold without executing code; anything else does not count.
    #[test]
    fn round52_literal_initializers() {
        isolated_test!(round52_literal_initializers);
        let source = r#"#![no_std]
pub struct Origin { pub file: &'static str, pub offset: u32, pub line: i32 }
pub struct WithDefault { pub a: u32 }
const fn f() -> u32 { 1 }
const K: u32 = 2;
pub static L_FILES: [(&str, u64); 2] = [("a.rx", 1), ("b.rx", 2)];
pub static L_ORIGINS: [Origin; 1] = [Origin { file: "a.rx", offset: 3, line: -4 }];
pub static L_REPEAT: [u8; 4] = [0; 4];
pub static L_REF: &[u32] = &[1, 2];
pub const L_SCALAR: (u32, bool) = (1, true);
pub static N_CALL: u32 = f();
pub static N_PATH: u32 = K;
pub static N_BLOCK: u32 = { 3 };
pub static N_COUNT: [u8; K as usize] = [0; K as usize];
pub static N_BINARY: u32 = 1 + 2;
"#;
        let path = std::env::temp_dir().join(format!("relax-r52-literal-{}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        prog.load_crate("r52_literal", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        for i in 0..prog.defs.len() {
            let d = DefId(i as u32);
            let name = prog.name(d).to_string();
            if !(name.starts_with("L_") || name.starts_with("N_")) || !matches!(prog.def(d).kind, DefKind::Const | DefKind::Static) { continue; }
            let e = relax_types::const_eval::const_body(&prog, d).unwrap();
            assert_eq!(literal_initializer(&prog.files[prog.def(d).file as usize], e, 0), name.starts_with("L_"), "{name}");
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    /// A refused edit's re-check lists the type error the first attempt found (path:line:col and
    /// message), not only the summary its retry adds.
    #[test]
    fn a_refused_edit_reports_its_type_error_not_only_the_summary() {
        isolated_test!(a_refused_edit_reports_its_type_error_not_only_the_summary);
        let e0308 = "/c/main.rs:51:24: E0308: mismatched types: expected `u32`, found `&str`".to_string();
        let bare = "/c/main.rs:53:13: type checking failed due to previous errors";
        for summary in [
            bare.to_string(),
            format!("{bare}: first error: /c/main.rs:51:24: E0308: mismatched types (already shown by the session)"),
            format!("{bare} (tainted by an error type at relax-types src/typeck.rs:2257)"),
        ] {
            assert_eq!(refusal_lines(vec![e0308.clone()], vec![summary.clone()]), vec![e0308.clone()]);
            // a retry that finds the error again adds nothing twice
            assert_eq!(refusal_lines(vec![e0308.clone()], vec![e0308.clone(), summary.clone()]), vec![e0308.clone()]);
            // only the summary known: it stays (something must say why)
            assert_eq!(refusal_lines(Vec::new(), vec![summary.clone()]), vec![summary]);
        }
        // a new reason of the retry is kept after the first ones
        let other = "/c/other.rs:3:1: E0425: cannot find value `y`".to_string();
        assert_eq!(refusal_lines(vec![e0308.clone()], vec![other.clone()]), vec![e0308, other]);
    }
}

#[cfg(test)]
mod dock_gate_tests {
    use super::DockGate;

    /// A dock app's code changes only with a sync: edits in its tree (a lane's build or checkout
    /// there) are held, and the round after the sync wrote a new revision applies.
    #[test]
    fn only_a_sync_opens_the_dock_gate() {
        let dir = std::env::temp_dir().join(format!("relax-dock-gate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rev = dir.join("FLEET-REVISION.txt");
        std::fs::write(&rev, "makepad aaaa\nsynced 1 (devhub sync)\n").unwrap();
        let mut gate = DockGate::new(rev.clone());
        // (no sync comes: the grace a sync's revision is given would only be waited out)
        gate.grace = std::time::Duration::ZERO;
        // files changed, no new revision: a lane's write into the tree
        assert!(!gate.synced(), "a change without a sync is held");
        assert!(!gate.held(["apps/tool-a/src/main.rs"].into_iter()), "held, and no sync came");
        assert!(!gate.synced());
        // the sync moved the files, then wrote the revision: this round applies, once
        std::fs::write(&rev, "makepad bbbb\nsynced 2 (devhub sync)\n").unwrap();
        assert!(gate.synced(), "the round after a sync applies");
        assert!(!gate.synced(), "and the next one holds again");
        // a revision file that went missing never opens the gate
        std::fs::remove_file(&rev).unwrap();
        assert!(!gate.synced());
        let _ = std::fs::remove_dir(&dir);
    }
}

#[cfg(test)]
mod ledger_tests {
    /// The 11-03 overlay loss: an overlay edit rewrites the edits ledger, and the round that first
    /// sees it move must stat every virtual file, whatever woke it (a kick or an empty drain before
    /// the ledger's own event, a full round, the poll without native events); a round that finds
    /// it standing still stats none of them.
    #[test]
    fn every_round_that_sees_the_edits_ledger_move_looks_at_every_virtual_file() {
        let at = |s| Some((std::time::UNIX_EPOCH + std::time::Duration::from_secs(s), 10));
        // files 0 and 2 are on disk, 1 and 3 virtual; the polled hot set is 0 and 1
        let (virt, hot) = ([false, true, false, true], [0, 1]);
        let none = Vec::<usize>::new();
        let mut ledger = super::Ledger(at(1));
        assert_eq!(ledger.round(at(1), false, Some(vec![]), &hot, &virt), none, "at rest: an empty drain stats nothing");
        assert_eq!(ledger.round(at(1), true, None, &hot, &virt), [0, 2], "at rest: a full round stats the disk files only");
        assert_eq!(ledger.round(at(2), false, Some(vec![]), &hot, &virt), [1, 3], "a round before the ledger's event: every virtual file");
        assert_eq!(ledger.round(at(2), true, None, &hot, &virt), [0, 2], "the event's full round after that: the disk files");
        assert_eq!(ledger.round(at(2), false, None, &hot, &virt), [0], "no native events: the hot set's disk files");
        assert_eq!(ledger.round(at(3), false, None, &hot, &virt), [0, 1, 3], "no native events, the ledger moved: and every virtual file");
        assert_eq!(ledger.round(at(3), false, Some(vec![3]), &hot, &virt), [3], "a virtual file the watch named (an in-app edit leaves the ledger)");
    }
}

#[cfg(all(test, unix))]
mod program_reads_tests {
    use crate::reload_async_tests::{in_child, live_app};
    use crate::value_tests::vfs_store;

    const LOOK: &str = r#"pub fn look(out: &mut u64) {
    let read = std::fs::read_to_string("../data/game.splash").map_or(0, |s| s.len() as u64);
    let missing = std::fs::File::open("../data/missing.splash").is_err() as u64;
    let listed = std::fs::read_dir("../levels").map_or(0, |d| d.count() as u64);
    let probed = std::path::Path::new("../data/probe.txt").exists() as u64;
    let virt = std::fs::read_to_string("/relax-program-reads/m/res/race.splash").map_or(0, |s| s.len() as u64);
    let virt_listed = std::fs::read_dir("/relax-program-reads/m/res/levels").map_or(0, |d| d.count() as u64);
    *out = virt_listed * 100_000 + virt * 10_000 + read * 1000 + missing * 100 + listed * 10 + probed;
}
"#;

    /// What a live session's program reads is what its tests' verdict is about, wherever it lies
    /// and whether the disk or a virtual folder (an overlay run's sources) serves it: a session's
    /// `inputs` names the files it opened (found or not) or probed, and those in the folders it
    /// listed, by paths relative to its current folder too. A data file in no package kept a stale
    /// verdict when only sources counted (RACECARS game.splash, 11-12).
    #[test]
    fn a_live_programs_reads_are_what_its_verdict_covers() {
        in_child("reload::tests::program_reads_tests::a_live_programs_reads_are_what_its_verdict_covers", &["only"], |_| {
            let dir = std::env::temp_dir().join(format!("relax-reload-{}-{}", "program-reads", std::process::id()));
            let fixture = vfs_store::Fixture::new(&[("res/race.splash", b"12"), ("res/levels/one.splash", b"1")]);
            crate::vfs::mount("/relax-program-reads/m", fixture.store.clone(), &fixture.commit).unwrap();
            live_app("program-reads", &[("lib.rs", LOOK)], &["look"], |call, _| {
                std::fs::create_dir_all(dir.join("data")).unwrap();
                std::fs::create_dir_all(dir.join("levels")).unwrap();
                std::fs::write(dir.join("data/game.splash"), "12345").unwrap();
                std::fs::write(dir.join("data/other.splash"), "1").unwrap();
                std::fs::write(dir.join("levels/one.splash"), "1").unwrap();
                std::env::set_current_dir(dir.join("app")).unwrap();
                assert_eq!(call("look"), 125_110, "the program read 2 virtual bytes and listed one virtual level, read 5 bytes, missed one file, listed one level and probed nothing there");
                let asked = ["data/game.splash", "data/missing.splash", "levels/two.splash", "data/probe.txt", "data/other.splash", "app/src/lib.rs", "res/race.splash", "res/levels/two.splash"];
                let read = super::read_by_program(asked.into_iter(), &crate::inspect::ends_with_rel);
                assert!(read.contains(&"data/game.splash"), "a file read by a path relative to the program's folder: {read:?}");
                assert!(read.contains(&"data/missing.splash"), "a file the program opened and did not find: {read:?}");
                assert!(read.contains(&"levels/two.splash"), "a file new in a folder the program listed: {read:?}");
                assert!(read.contains(&"data/probe.txt"), "a path the program probed: {read:?}");
                assert!(!read.contains(&"data/other.splash"), "a file the program never looked at: {read:?}");
                assert!(!read.contains(&"app/src/lib.rs"), "the compiler's reads of the sources are not the program's: {read:?}");
                assert!(read.contains(&"res/race.splash"), "a file a virtual folder served: {read:?}");
                assert!(read.contains(&"res/levels/two.splash"), "a file new in a virtual folder the program listed: {read:?}");
                // Each look moves its path's tick; a path is fresh for the watcher once.
                let race = |r: &super::ProgramReads| r.paths.iter().find(|(p, _)| p.ends_with("res/race.splash")).map(|(p, t)| (p.clone(), *t)).expect("the virtual file read");
                let (path, tick) = race(super::PROGRAM_READS.lock().unwrap().as_ref().unwrap());
                // A save of a file the program read reaches it as a resource through the edits
                // folder ([`Resources`]): an edit of a read file or one new in a listed folder, once;
                // an edit of a file it never looked at, never.
                let edits = dir.join("edits");
                std::fs::create_dir_all(&edits).unwrap();
                crate::vfs::set_edits(Some(edits.clone()));
                let mut res = super::Resources::now(&super::Look::new());
                assert_eq!(res.changed(&super::Look::new()), Vec::<String>::new(), "nothing saved since");
                let place = |p: &str| edits.join(crate::vfs::edit_rel(p).expect("a store file has a place in the edits folder"));
                let other = path.replace("res/race.splash", "res/other.splash");
                let level = path.replace("res/race.splash", "res/levels/two.splash");
                for p in [&path, &other, &level] {
                    std::fs::create_dir_all(place(p).parent().unwrap()).unwrap();
                    std::fs::write(place(p), "edited").unwrap();
                }
                let found = res.changed(&super::Look::new());
                assert!(found.contains(&path), "a read file's edit: {found:?}");
                assert!(found.contains(&level), "a file new in a folder the program listed: {found:?}");
                assert!(!found.contains(&other), "a file the program never looked at: {found:?}");
                assert_eq!(res.changed(&super::Look::new()), Vec::<String>::new(), "each edit once");
                // The program's own writes are no save's: a read file it writes and one it adds in
                // a listed folder are never told it, a save of another read file still is.
                let write = |p: &str| {
                    let (mut out, mut len) = (std::ptr::null(), 0usize);
                    let id = crate::vfs::relax_vfs_edit(p.as_ptr(), p.len(), 2, &mut out, &mut len);
                    assert_ne!(id, 0, "{p}: the program can write it");
                    let disk = String::from_utf8(unsafe { std::slice::from_raw_parts(out, len) }.to_vec()).unwrap();
                    crate::vfs::relax_vfs_release(id);
                    std::fs::write(disk, "the program's own").unwrap();
                };
                let added = path.replace("res/race.splash", "res/levels/three.splash");
                write(&path);
                write(&added);
                assert_eq!(res.changed(&super::Look::new()), Vec::<String>::new(), "the program's own writes are not told it");
                std::fs::write(place(&level), "saved again").unwrap();
                let folder = path.replace("res/race.splash", "res/levels");
                assert_eq!(res.changed(&super::Look::new()), vec![folder, level.clone()], "a save of a file in the folder beside them is, and the folder");
                crate::vfs::set_edits(None);
                assert_eq!(call("look"), 125_110, "read again without the edits, the program sees what it saw");
                let (_, again) = race(super::PROGRAM_READS.lock().unwrap().as_ref().unwrap());
                assert!(again > tick, "a look again moves the path's tick: {tick} then {again}");
            });
        });
    }
}

#[cfg(test)]
mod patched_tests {
    /// A program that keeps up hears each patch's files, the items whose bodies it changed and
    /// what it changed besides; one that fell behind hears everything since it last asked. A
    /// patch that changed a layout as well still names the bodies it changed: a Button layout
    /// patch said "every item changed", and an app's designs ran again as edits of their text,
    /// its title reset (11-28).
    #[test]
    fn a_program_hears_the_items_each_patch_changed() {
        use super::Beyond;
        let v = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let mut p = super::Patched::new();
        p.land(v(&["a.rs"]).into_iter(), v(&["handle_event"]), Beyond::default());
        assert_eq!(p.since(0), "1 -\na.rs\n\thandle_event\n");
        p.land(v(&["a.rs", "b.rs"]).into_iter(), v(&["script_mod"]), Beyond::default());
        assert_eq!(p.since(1), "2 -\na.rs\nb.rs\n\tscript_mod\n");
        assert_eq!(p.since(0), "2 -\na.rs\nb.rs\n\thandle_event\n\tscript_mod\n");
        p.land(v(&["b.rs"]).into_iter(), v(&["draw_walk"]), Beyond { layouts: true, ..Beyond::default() });
        assert_eq!(p.since(2), "3 l\nb.rs\n\tdraw_walk\n", "a layout patch names its bodies");
        assert_eq!(p.since(3), "3 -\n");
        p.land(v(&["c.rs"]).into_iter(), Vec::new(), Beyond { values: true, items: true, ..Beyond::default() });
        assert_eq!(p.since(3), "4 vi\nc.rs\n");
        assert_eq!(p.since(2), "4 vli\nb.rs\nc.rs\n\tdraw_walk\n", "a program behind hears every kind since");
        p.land(v(&["c.rs"]).into_iter(), Vec::new(), Beyond::ALL);
        assert_eq!(p.since(4), "5 vlid\nc.rs\n");
        // A file the program read that the save changed (a kit) waits for the save's patch and is
        // told with it; one whose save changed no compiled input is told alone, at a count of its
        // own that installs no code (no file, no item, not every item); with none waiting, nothing.
        p.waiting.push("/m/kits/hud.splash".into());
        p.land(v(&["a.rs"]).into_iter(), v(&["handle_event"]), Beyond::default());
        assert_eq!(p.since(5), "6 -\na.rs\n\thandle_event\n\u{1e}/m/kits/hud.splash\n", "the resource rides with its save's patch");
        assert!(!p.land_resources(), "nothing waits: nothing is told");
        assert_eq!(p.count, 6);
        p.waiting.push("/m/kits/steel.splash".into());
        assert!(p.land_resources());
        assert_eq!(p.since(6), "7 -\n\u{1e}/m/kits/steel.splash\n", "told alone: a count of its own, no code");
        assert!(p.waiting.is_empty());
    }
}

#[cfg(all(test, unix))]
mod commit_tests {
    use crate::value_tests::vfs_store;

    /// An overlay edit devhub's ship-done committed (its file, then the ledger renamed) is taken
    /// at one look; a file written after the ledger (an app's own write, or the next ship's
    /// before its ledger) still settles first.
    #[test]
    fn an_overlay_edit_is_whole_once_the_ledger_after_it_moved() {
        isolated_test!(an_overlay_edit_is_whole_once_the_ledger_after_it_moved);
        let fixture = vfs_store::Fixture::new(&[("app/a.rs", b"a"), ("app/b.rs", b"b")]);
        let root = "/relax-live-commit/vfs/m";
        crate::vfs::mount(root, fixture.store.clone(), &fixture.commit).unwrap();
        let edits = std::env::temp_dir().join(format!("relax-live-commit-{}", std::process::id()));
        std::fs::create_dir_all(edits.join("app")).unwrap();
        crate::vfs::set_edits(Some(edits.clone()));
        let (a, b) = (format!("{root}/app/a.rs"), format!("{root}/app/b.rs"));
        let put = |rel: &str, text: &str| {
            let tmp = edits.join(format!("{rel}.part"));
            std::fs::write(&tmp, text).unwrap();
            std::fs::rename(&tmp, edits.join(rel)).unwrap();
        };
        // ctimes are the clock's coarse ticks: a write meant to come later waits one out
        let tick = || std::thread::sleep(std::time::Duration::from_millis(20));
        put("app/a.rs", "a2");
        put(".makepad-run-edits", "app/a.rs\tnew\n");
        let whole = |paths: &[&str]| super::committed_by_ledger(paths.iter().copied());
        assert!(whole(&[a.as_str()]), "a shipped edit is whole once its ledger moved");
        tick();
        put("app/b.rs", "b2");
        assert!(!whole(&[a.as_str(), b.as_str()]), "a file written after the ledger settles first");
        tick();
        put(".makepad-run-edits", "app/a.rs\tnew\napp/b.rs\tnew\n");
        assert!(whole(&[a.as_str(), b.as_str()]), "its own ledger commits it");
        assert!(!whole(&[a.as_str(), "/tmp/not-in-a-store.rs"]), "a disk file settles as any save does");
        assert!(!whole(&[]), "nothing changed is nothing committed");
        crate::vfs::set_edits(None);
        let _ = std::fs::remove_dir_all(&edits);
    }

    /// A ship that takes one edit back and changes another file is whole only at its ledger:
    /// ship-done removes the taken-back file first, renames the ship's files in, then the
    /// whiteouts and the ledger. The removal alone was taken as whole, one look before the other
    /// file was in: a two-file ship patched as two groups, and the tests' verdict on the first
    /// was taken for the ship's (11-17).
    #[test]
    fn a_taken_back_edit_is_whole_only_at_its_ledger() {
        isolated_test!(a_taken_back_edit_is_whole_only_at_its_ledger);
        let fixture = vfs_store::Fixture::new(&[("app/a.rs", b"a"), ("app/b.rs", b"b")]);
        let root = "/relax-live-takeback/vfs/m";
        crate::vfs::mount(root, fixture.store.clone(), &fixture.commit).unwrap();
        let edits = std::env::temp_dir().join(format!("relax-live-takeback-{}", std::process::id()));
        std::fs::create_dir_all(edits.join("app")).unwrap();
        crate::vfs::set_edits(Some(edits.clone()));
        let (a, b) = (format!("{root}/app/a.rs"), format!("{root}/app/b.rs"));
        let put = |rel: &str, text: &str| {
            let tmp = edits.join(format!("{rel}.part"));
            std::fs::write(&tmp, text).unwrap();
            std::fs::rename(&tmp, edits.join(rel)).unwrap();
        };
        let tick = || std::thread::sleep(std::time::Duration::from_millis(20));
        let whole = |paths: &[&str]| super::committed_by_ledger(paths.iter().copied());
        put("app/a.rs", "a2");
        put("app/b.rs", "b2");
        put(".makepad-run-edits", "app/a.rs\tnew\napp/b.rs\tnew\n");
        tick();
        std::fs::remove_file(edits.join("app/a.rs")).unwrap();
        assert!(!whole(&[a.as_str()]), "the ledger still names the taken-back edit: the rest of its ship may not be in yet");
        put("app/b.rs", "b3");
        tick();
        put(".makepad-run-deleted", "");
        put(".makepad-run-edits", "app/b.rs\tnew\n");
        assert!(whole(&[a.as_str(), b.as_str()]), "its ledger commits the take-back and the new file together");
        // a whiteout's list is renamed after every file of its ship
        tick();
        std::fs::remove_file(edits.join("app/b.rs")).unwrap();
        assert!(!whole(&[b.as_str()]), "an edit gone that no whiteout names yet waits");
        put(".makepad-run-deleted", "app/b.rs\n");
        assert!(whole(&[b.as_str()]), "its whiteout comes after the ship's files: whole");
        crate::vfs::set_edits(None);
        let _ = std::fs::remove_dir_all(&edits);
    }

    /// A ship's folder is no edit: a round that sees a mounted store's folder change (a shipped
    /// file on its way into it) and nothing else answers nothing, and the file's own round answers
    /// the ship. A data file the program has not loaded is answered (the tests may read it). The
    /// disk's `is_dir` said "a file" of every virtual folder, and a red's ship was answered with a
    /// rerun of the code from before it: it passed (11-17).
    #[test]
    fn a_ships_folder_is_never_answered_as_its_edit() {
        isolated_test!(a_ships_folder_is_never_answered_as_its_edit);
        let fixture = vfs_store::Fixture::new(&[("app/src/canvas/draw.rs", b"a"), ("app/data.txt", b"d")]);
        let root = "/relax-live-folder/vfs/m";
        crate::vfs::mount(root, fixture.store.clone(), &fixture.commit).unwrap();
        let edits = std::env::temp_dir().join(format!("relax-live-folder-{}", std::process::id()));
        std::fs::create_dir_all(edits.join("app/src/added")).unwrap();
        crate::vfs::set_edits(Some(edits.clone()));
        assert!(!super::answers_unloaded(&format!("{root}/app/src/canvas")), "a folder of the store: no edit of its own");
        assert!(!super::answers_unloaded(&format!("{root}/app/src/added")), "a folder only the edits folder has: no edit of its own");
        assert!(super::answers_unloaded(&format!("{root}/app/data.txt")), "a data file the program has not loaded: its tests answer it");
        crate::vfs::set_edits(None);
        let _ = std::fs::remove_dir_all(&edits);
    }

    /// An overlay edit seen between its file's rename and its ledger's goes on when the watch
    /// hears the ledger, not a quiet window later: the settle waits on the live watch.
    #[test]
    fn the_watch_wakes_at_the_ledger_that_commits_an_overlay_edit() {
        isolated_test!(the_watch_wakes_at_the_ledger_that_commits_an_overlay_edit);
        let fixture = vfs_store::Fixture::new(&[("app/a.rs", b"a")]);
        let root = "/relax-live-wake/vfs/m";
        crate::vfs::mount(root, fixture.store.clone(), &fixture.commit).unwrap();
        let edits = std::env::temp_dir().join(format!("relax-live-wake-{}", std::process::id()));
        std::fs::create_dir_all(edits.join("app")).unwrap();
        crate::vfs::set_edits(Some(edits.clone()));
        let a = format!("{root}/app/a.rs");
        let put = |rel: &str, text: &str| {
            let tmp = edits.join(format!("{rel}.part"));
            std::fs::write(&tmp, text).unwrap();
            std::fs::rename(&tmp, edits.join(rel)).unwrap();
        };
        let tick = || std::thread::sleep(std::time::Duration::from_millis(20));
        put(".makepad-run-edits", "");
        let mut watch = super::LiveWatch::new(std::iter::once(a.as_str())).expect("a native watch");
        tick();
        put("app/a.rs", "a2");
        let whole = || super::committed_by_ledger(std::iter::once(a.as_str()));
        assert!(!whole(), "its ledger has not moved yet");
        let start = std::time::Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                tick();
                put(".makepad-run-edits", "app/a.rs\tnew\n");
            });
            // the file's own event may come first: each wakeup looks again
            while !whole() {
                watch.wait(Some(std::time::Duration::from_secs(30)));
                let _ = watch.changed();
            }
        });
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "woken by the ledger's rename, not a timeout ({:?})", start.elapsed());
        crate::vfs::set_edits(None);
        let _ = std::fs::remove_dir_all(&edits);
    }

    /// A ship's files settle as one save however far apart its writer renames them in: a save of
    /// a mounted store's files is whole at the ledger ship-done renames last, never at a quiet
    /// window. A busy box spaced one ship's two files 300 ms apart; the first was patched alone,
    /// refused E0560 on the new field of a struct the second changed, and cargo built the ship
    /// (11-24). A disk save, a store file the program wrote itself (its ledger record comes before
    /// its content) and an edits folder without a ledger still settle at the window.
    #[test]
    fn a_ships_files_settle_as_one_save_however_far_apart() {
        isolated_test!(a_ships_files_settle_as_one_save_however_far_apart);
        let fixture = vfs_store::Fixture::new(&[("app/a.rs", b"a"), ("app/b.rs", b"b"), ("app/c.rs", b"c")]);
        let root = "/relax-live-apart/vfs/m";
        crate::vfs::mount(root, fixture.store.clone(), &fixture.commit).unwrap();
        let edits = std::env::temp_dir().join(format!("relax-live-apart-{}", std::process::id()));
        std::fs::create_dir_all(edits.join("app")).unwrap();
        crate::vfs::set_edits(Some(edits.clone()));
        let put = |rel: &str, text: &str| {
            let tmp = edits.join(format!("{rel}.part"));
            std::fs::write(&tmp, text).unwrap();
            std::fs::rename(&tmp, edits.join(rel)).unwrap();
        };
        let tick = || std::thread::sleep(std::time::Duration::from_millis(20));
        let disk = edits.with_extension("disk.rs").to_string_lossy().into_owned();
        std::fs::write(&disk, "d").unwrap();
        put(".makepad-run-edits", "");
        tick();
        let (a, b, c) = (format!("{root}/app/a.rs"), format!("{root}/app/b.rs"), format!("{root}/app/c.rs"));
        let mut files: Vec<(String, u32, Option<(std::time::SystemTime, u64)>)> = [&a, &b, &c, &disk].iter().map(|p| (p.to_string(), 0, None)).collect();
        let virt = super::Virtual::of(&files);
        let look = super::Look::new();
        for k in 0..files.len() { files[k].2 = look.stamp(&virt, k, &files[k].0); }
        let mut events = super::LiveWatch::new(files.iter().map(|f| f.0.as_str()));
        let (mut inputs, mut repositories) = (super::Inputs::default(), super::git::Repositories::default());
        let settled_git = repositories.snapshot();
        // ship-done: a.rs, b.rs 250 ms after it, then the ledger; the round saw a.rs
        put("app/a.rs", "a2");
        let mut changed = vec![0];
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(250));
                put("app/b.rs", "b2");
                tick();
                put(".makepad-run-edits", "app/a.rs\tnew\napp/b.rs\tnew\n");
            });
            let mut wait = super::SettleWait::new(String::new());
            super::settle_save(&mut files, &virt, &mut changed, &mut events, &mut inputs, &mut repositories, &settled_git, &mut wait, super::LIVE_QUIET);
        });
        assert_eq!(changed, [0, 1], "the ship's second file, in 250 ms after its first, settles with it");
        assert!(super::committed_by_ledger([a.as_str(), b.as_str()].into_iter()), "and the save ends at its ledger");
        let awaits = |p: &str| super::awaits_ledger(std::iter::once(p));
        assert!(!awaits(&disk), "a disk save settles at the window");
        let (mut out, mut len) = (std::ptr::null(), 0usize);
        let id = crate::vfs::relax_vfs_edit(c.as_ptr(), c.len(), 2, &mut out, &mut len);
        assert_ne!(id, 0, "the program can write c.rs");
        crate::vfs::relax_vfs_release(id);
        assert!(!awaits(&c), "a store file the program wrote itself settles at the window");
        assert!(awaits(&b), "a store file only a ship writes waits for its ledger");
        std::fs::remove_file(edits.join(".makepad-run-edits")).unwrap();
        assert!(!awaits(&b), "an edits folder without a ledger has none to wait for");
        crate::vfs::set_edits(None);
        let _ = std::fs::remove_dir_all(&edits);
        let _ = std::fs::remove_file(&disk);
    }
}

#[cfg(test)]
mod enum_return_tests {
    use super::*;
    use crate::reload_async_tests::{in_child, live_app};

    const LIB: &str = r#"mod caller;
pub use caller::*;
pub enum Msg { A(f64), B }
#[inline(never)]
pub fn make(n: u64) -> Msg { if n < 9 { Msg::A(n as f64 + 0.5) } else { Msg::B } }
"#;
    const HELD: &str = "pub static mut HELD: Msg = Msg::B;\npub fn hold(out: &mut u64) { unsafe { HELD = make(2); } *out = 1; }\n";
    const CALLER: &str = r#"use crate::{make, Msg};
pub fn first(out: &mut u64) {
    *out = match make(std::hint::black_box(3)) { Msg::A(x) => (x * 2.0) as u64, _ => 0 };
}
"#;

    /// An enum returned in registers (lower's ret_parts) gains a variant that keeps its layout and
    /// changes how it is returned: not in place, where a caller of an untouched file would read
    /// the old registers. With a running value it restarts, with none its users are rebuilt.
    #[test]
    fn an_added_variant_that_changes_the_return_registers_is_not_placed() {
        in_child("reload::tests::enum_return_tests::an_added_variant_that_changes_the_return_registers_is_not_placed",
            &["held f64", "held u64", "held [u64; 1]", "held [u32; 2]", "free u64", "free [u64; 1]", "free [u32; 2]"], |case| {
            let (kind, payload) = case.split_once(' ').unwrap();
            let held = kind == "held";
            let lib = if held { format!("{LIB}{HELD}") } else { LIB.to_string() };
            let names: &[&str] = if held { &["first", "hold"] } else { &["first"] };
            live_app(&format!("enum-return-{kind}"), &[("lib.rs", &lib), ("caller.rs", CALLER)], names, |call, edit| {
                assert_eq!(call("first"), 7);
                if held { assert_eq!(call("hold"), 1); }
                let outcome = edit("lib.rs", &[("A(f64), B }", &format!("A(f64), B, C({payload}) }}"))]);
                // (one more f64 is returned as before: in place)
                let restarts = held && payload != "f64";
                assert_eq!(outcome.rung, if restarts { Rung::Restart } else { Rung::Patch }, "{case}: {:?}", outcome.lines);
                // (`[u32; 2]` moves the tag's end too, which is asked first)
                let otherwise = outcome.lines.iter().any(|l| l.contains("it would be returned otherwise"));
                assert_eq!(otherwise, restarts && payload != "[u32; 2]", "{case}: {:?}", outcome.lines);
                assert_eq!(call("first"), 7, "{case}");
            });
        });
    }
}
