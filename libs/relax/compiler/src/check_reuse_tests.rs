//! check_reuse.rs: a check that reuses verdicts prints what a check of every crate prints, warm
//! and after each kind of input change, and checks again the crates the change can reach. Each
//! check runs in a child process (the lint sink is the process's) on a package on disk: crate
//! `pkg` (lib.rs, the root) and crate `bin0` (bin.rs, a binary that uses it), the verdict store in
//! the package's `store` folder. The check of every crate it is compared with verifies the stored
//! body verdicts (check_bodies.rs, Verify mode): one that differs from its body's check fails it.

const CHILD: &str = "RELAX_CHECK_REUSE_CHILD";

/// One check's output: its diagnostic lines (as printed), how many crates it reused, whether it
/// reused all (nothing checked), how many bodies it replayed from stored verdicts, how many
/// stored body verdicts it verified, how many replayed bodies it checked after all for an import
/// report their stored uses decided and how many of those candidates that cleared, how many item
/// cells of a checked crate a body computed first, how many crates' item checks it replayed from
/// stored item verdicts, how many item verdicts it verified, how many replayed item definitions
/// it checked after all, how many constants and statics stood as a check evaluated them, its
/// exit code.
#[derive(Debug)]
struct Run { diags: Vec<String>, hits: usize, full: bool, replayed: usize, verified: usize, rechecked: usize, cleared: usize, in_body: usize, items: usize, items_verified: usize, items_again: usize, stood: usize, code: i32 }

/// The check of the package in `dir` in a child (`reuse_child`), with the store when `reuse`,
/// the variables `env` set.
fn check_in_child(dir: &std::path::Path, reuse: bool, env: &[(&str, &str)]) -> Run {
    check_in_child_store(dir, reuse, &dir.join("store"), env)
}

/// A child check with an explicit verdict store, so separate workspaces can use the same one.
fn check_in_child_store(dir: &std::path::Path, reuse: bool, store: &std::path::Path, env: &[(&str, &str)]) -> Run {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "check_reuse_tests::reuse_child", "--nocapture", "--test-threads=1", "--format=terse"])
        .env(CHILD, dir).env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_CHECK_REUSE_STORE").env_remove("RELAX_CACHE");
    if reuse { cmd.env("RELAX_CHECK_REUSE_STORE", store); }
    for (k, v) in env { cmd.env(k, v); }
    let out = crate::test_child::output(&mut cmd);
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
    let mut run = Run { diags: Vec::new(), hits: 0, full: false, replayed: 0, verified: 0, rechecked: 0, cleared: 0, in_body: 0, items: 0, items_verified: 0, items_again: 0, stood: 0, code: -1 };
    for l in stderr.lines().chain(stdout.lines()) {
        if l.contains(": warning: ") || l.contains(": error: ") || l.contains(": E0") || l.contains("internal: ") { run.diags.push(l.to_string()); }
        let count = |what: &str| l.strip_prefix("relax check: ").and_then(|r| r.split_once(what)).and_then(|(n, _)| n.split(' ').next()?.parse().ok());
        if let Some(n) = count(" bodies replayed from stored verdicts") { run.replayed = n; }
        if let Some(n) = count(" stored body verdicts verified") { run.verified = n; }
        if let Some((n, v)) = l.strip_prefix("relax check: item checks of ").and_then(|r| r.split_once(" crates replayed from stored verdicts, ")) {
            (run.items, run.items_verified) = (n.parse().unwrap(), v.split(' ').next().unwrap().parse().unwrap());
        }
        if let Some(n) = count(" constants and statics stand as evaluated") { run.stood = n; }
        if let Some(n) = l.strip_prefix("relax check: item checks run after all: ") { run.items_again = n.split(' ').next().unwrap().parse().unwrap(); }
        if let Some((_, r)) = l.strip_prefix("relax check: unused-import candidates in ").and_then(|r| r.split_once(" with replayed bodies: ")) {
            run.rechecked = r.split(' ').next().unwrap().parse().unwrap();
        }
        if let Some(n) = l.strip_prefix("relax check: unused-import candidates cleared by a recheck: ") { run.cleared = n.parse().unwrap(); }
        if let Some(n) = l.strip_prefix("relax check: items resolved in a body: ") { run.in_body = n.split(' ').next().unwrap().parse().unwrap(); }
        // "N of M crates unchanged since a passing check" (some checked), "M crates unchanged .." (none)
        if let Some((n, _)) = l.strip_prefix("relax check: ").and_then(|r| r.split_once(" crates unchanged since a passing check")) {
            match n.split_once(" of ") {
                Some((h, _)) => run.hits = h.parse().unwrap(),
                None => (run.hits, run.full) = (n.parse().unwrap(), true),
            }
        }
        if let Some(c) = l.strip_prefix("reuse child exit ") { run.code = c.parse().unwrap(); }
    }
    // the owners phase computes every item cell of a fresh crate (body_facts.rs item_text): no
    // body is the first to read interface text, so no check's import uses depend on which bodies
    // ran. (Replayed item checks compute none: their stored verdict holds those uses.)
    assert!(run.items > 0 || run.in_body == 0, "interface text first read in a body: {}", stderr.lines().find(|l| l.contains("items resolved in a body")).unwrap_or(""));
    run
}

/// In a child (CHILD names the package folder): `makepad check` of the package, as run.rs runs
/// it -- the verdicts looked up after the load, the stored diagnostics printed when every crate is
/// unchanged, else the check reusing them. RELAX_CHECK_REUSE_FEATURES: the root's features.
#[test]
fn reuse_child() {
    let Some(dir) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else { return };
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let mut sess = crate::Session::default();
    sess.options.const_fuel = true;
    sess.options.tiny_const_eval_limit = std::env::var_os("RELAX_CHECK_REUSE_TINY_CONST_LIMIT").is_some();
    let sess = std::sync::Arc::new(sess);
    relax_types::macros::uses::record(true);
    relax_front::program::set_record_import_uses(true);
    crate::borrowck::event::set_check_scope();
    let mut prog = crate::program::Program::new(&sess);
    let (core, std_deps) = crate::load_std_crates(&sess, &mut prog).unwrap();
    let features: Vec<String> = std::env::var("RELAX_CHECK_REUSE_FEATURES").unwrap_or_default().split(',').filter(|f| !f.is_empty()).map(str::to_string).collect();
    let root = prog.load_crate_deferred("pkg", dir.join("lib.rs").to_str().unwrap(), 2021, crate::program_cfg(&sess, &features), std_deps.clone()).unwrap();
    let mut deps = std_deps.clone();
    deps.push((prog.syms.intern("pkg"), root));
    let bin = prog.load_crate_deferred("bin0", dir.join("bin.rs").to_str().unwrap(), 2021, crate::program_cfg(&sess, &[]), deps).unwrap();
    prog.crates[bin as usize].is_bin = true;
    let crates = vec![root, bin];
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    // name lookups memoized across bodies, as in the check (jit.rs: the unit's program)
    prog.body_memos.store(true, std::sync::atomic::Ordering::Relaxed);
    let pre = std::mem::take(&mut prog.errors);
    // the store's mode as a check reads it: RELAX_CACHE=verify, a Verify check
    let mode = if std::env::var("RELAX_CACHE").as_deref() == Ok("verify") { crate::cache::Mode::Verify } else { crate::cache::Mode::On };
    let mut reuse = std::env::var_os("RELAX_CHECK_REUSE_STORE").and_then(|s| crate::check_reuse::Reuse::open_in(&prog, root, &crates, std::path::Path::new(&s), mode));
    if let Some(r) = reuse.as_ref().filter(|r| r.full()) {
        eprintln!("reuse child exit {}", crate::check_reuse::print_reused_texts(&r.reused_texts(&prog), r.crates()));
        return;
    }
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    if let Some(r) = reuse.as_mut() { r.sig_clean = tcx.errors.is_empty(); }
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let code = match reuse.as_mut() {
        Some(r) => crate::check::check_crate_reusing(&mut u, root, &crates, pre, r).0,
        None => crate::check::check_crate(&mut u, root, &crates, pre, false).0,
    };
    // a check memoizes every lookup with the import uses it went through: no hit can take an
    // answer that holds none for "no uses" (memo_hit looks such an answer up again)
    let unrecorded = u.prog.scope_cache.snapshot().values().filter(|v| v.1.is_none()).count()
        + u.prog.glob_cache.snapshot().values().filter(|v| v.1.is_none()).count();
    assert_eq!(unrecorded, 0, "memo answers without their import uses");
    eprintln!("reuse child exit {code}");
    std::mem::forget(u);
}

/// A package folder with `files` (lib.rs, bin.rs, ..), empty store. The store's folder is made as
/// a run makes its cache folder, owner-only: under umask 002 the store refuses a group-writable one.
fn package(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("relax-check-reuse-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    crate::pack::ensure_private_dir(&dir.join("store")).unwrap();
    for (f, src) in files { std::fs::write(dir.join(f), src).unwrap(); }
    dir
}

/// The check reusing verdicts, and the check of every crate verifying the stored body verdicts
/// (with the variables `env`, and RELAX_CACHE=verify: the store's mode is no part of the
/// keys it looks up): they print the same.
fn reused_and_verified(dir: &std::path::Path, env: &[(&str, &str)], what: &str) -> (Run, Run) {
    let reused = check_in_child(dir, true, env);
    let verify: Vec<(&str, &str)> = env.iter().copied().chain([("RELAX_CACHE", "verify")]).collect();
    let cold = check_in_child(dir, true, &verify);
    assert!(cold.code >= 0 && !cold.diags.is_empty() && cold.hits == 0, "{what}: {cold:?}");
    assert_eq!((&reused.diags, reused.code), (&cold.diags, cold.code), "{what}: reused {reused:?}, cold {cold:?}");
    (reused, cold)
}

/// The check before an input change (storing verdicts), and after it: what the check after the
/// change prints is what a check of every crate prints then, and it reuses `hits` crates.
fn changed(name: &str, files: &[(&str, &str)], before: &[(&str, &str)], change: impl FnOnce(&std::path::Path), after: &[(&str, &str)], hits: usize) {
    if std::env::var_os(CHILD).is_some() { return; }
    let dir = package(name, files);
    let first = check_in_child(&dir, true, before);
    assert_eq!(first.hits, 0, "{first:?}");
    change(&dir);
    let (reused, _) = reused_and_verified(&dir, after, "after the change");
    assert_eq!(reused.hits, hits, "{reused:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

const LIB: &str = "pub fn f() -> u32 { 1 }\nfn unused_in_lib() {}\n";
const BIN: &str = "fn main() { let x = pkg::f(); }\nfn unused_in_bin() {}\n";

#[test]
fn body_facts_nested_typeck_reused_opaque_does_not_leak() {
    if std::env::var_os(CHILD).is_some() { return; }
    let dep = "mod inner { pub struct Item; } use inner::Item;
        pub fn make() -> impl Iterator<Item = Item> { core::iter::once(Item) }";
    let app = "fn needs_send<T: Send>(_: T) {}
        fn settled() { let it = pkg::make(); needs_send(move || it.count()); }
        fn main() { settled(); } fn unused_in_bin() {}";
    let dir = package("nested-opaque", &[("lib.rs", dep), ("bin.rs", app)]);
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.hits, first.code), (0, 0), "{first:?}");
    // Change the calling body so that it must actually run with the dependency reused.
    std::fs::write(dir.join("bin.rs"), app.replace("it.count()", "{ let n = it.count(); n }")).unwrap();
    let (warm, verified) = reused_and_verified(&dir, &[], "opaque Send with a reused dependency");
    assert_eq!((warm.hits, warm.code), (1, 0), "{warm:?}");
    assert!(verified.verified > 0, "fresh checks compared the newly stored body facts: {verified:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

fn places_digest(source: &str) -> (u128, u128) {
    let pf = crate::parser::parse_owned(&std::sync::Arc::new(crate::Session::default()), source.as_bytes().to_vec(), 2021).unwrap();
    // The crate fixpoint found a tracked const fn and its imported alias.
    let places = crate::check_reuse::CratePlaces { coarse: false, names: vec!["alias".into(), "tracked".into()] };
    (crate::cache::file_digest(&pf).iface, crate::cache::check_extra(&pf, &places))
}

#[test]
fn check_extra_ignores_caller_param_and_field_line_shift() {
    let src = "fn top() {}\nfn f(caller: u32, mut line: u32) { let _ = (caller, line); }
        struct S { caller: u32 } mod caller { pub struct Req; } fn g(x: crate::caller::Req) {}
        async fn h(s: &S) -> u32 { s.caller } use dep::tracked as alias; fn calls() { alias(); }";
    let before = places_digest(src);
    assert_eq!(before.1, 0, "declarations, fields and imports have no call position");
    assert_eq!(before, places_digest(&src.replace("top() {}", "top() {\n\n\n}")));
}

#[test]
fn check_extra_detects_real_location_caller_and_line_macro_shift() {
    let cases = [
        "fn take(caller: [u8; core::panic::Location::caller().line() as usize]) {}",
        "struct S { caller: [u8; core::panic::Location::caller().line() as usize] }",
        "const N: usize = { let f = core::panic::Location::caller; f().line() as usize };",
        "const M: usize = (core::panic::Location::caller)().line() as usize;",
        "const X: usize = x.tracked();", "const X: usize = tracked::<usize>();",
        "const X: usize = tracked::<<S as Tr>::A>();",
        "use dep::tracked as alias; fn take(_: [u8; alias()]) {}",
        "use dep::tracked as alias; fn take(_: [u8; { let f = alias; f() }]) {}",
        "const L: u32 = line!(); #[track_caller] fn t() {} const _: () = { core::panic::Location::caller(); };",
    ];
    for source in cases {
        let before = places_digest(&format!("fn pad() {{}}\n{source}"));
        let after = places_digest(&format!("fn pad() {{\n}}\n{source}"));
        assert_ne!(before.1, 0, "{source}");
        assert_ne!(before.1, after.1, "moving the position read in {source}");
    }
}

/// A copy of the package in another worktree, over the same store, reuses every verdict and prints
/// its own paths (check_reuse.rs Stow), and the file it includes is its own: an edit of the copy's
/// checks the crate that reads it again. A diagnostic that names the first worktree's folder
/// outside a place (a value written in the source) binds its verdict to that worktree: the copy
/// checks that crate again and prints what a check of every crate prints there.
#[test]
fn a_copy_in_another_worktree_reuses_its_verdicts_with_its_own_paths() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = format!("{LIB}fn another_unused() {{}}\npub fn data() -> usize {{ include_str!(\"data.txt\").len() }}\n");
    let files = [("lib.rs", lib.as_str()), ("bin.rs", BIN), ("data.txt", "one"), ("Cargo.toml", "[workspace]\n")];
    let a = package("wt-a", &files);
    let b = package("wt-b", &files);
    let store = a.join("store");
    let (a_path, b_path) = (a.to_str().unwrap(), b.to_str().unwrap());
    let (in_a, in_b) = ([("RELAX_WORKSPACE", a_path)], [("RELAX_WORKSPACE", b_path)]);
    let verify = [("RELAX_WORKSPACE", b_path), ("RELAX_CACHE", "verify")];
    let first = check_in_child_store(&a, true, &store, &in_a);
    assert_eq!((first.hits, first.code), (0, 0), "{first:?}");
    let reused = check_in_child_store(&b, true, &store, &in_b);
    let cold = check_in_child_store(&b, false, &store, &in_b);
    assert!(reused.full && reused.hits == 2 && (reused.code, cold.code) == (0, 0), "the copy reuses every verdict: {reused:?}, {cold:?}");
    assert_eq!(reused.diags, cold.diags, "the copy prints what its check of every crate prints: {reused:?}, {cold:?}");
    assert!(reused.diags.iter().any(|d| d.contains(b_path)) && reused.diags.iter().all(|d| !d.contains(a_path)), "its own paths: {reused:?}");
    std::fs::write(b.join("data.txt"), "two!").unwrap();
    let reused = check_in_child_store(&b, true, &store, &in_b);
    assert_eq!((reused.hits, &reused.diags), (1, &cold.diags), "the copy's included file edited: the library checked again: {reused:?}");
    // the note names the folder as printed, and its literal escapes it (its `"`, and on Windows
    // its `\`): the warning prints the note's value, as rustc does
    let noted = format!("see {a_path}/notes, \"as written\"");
    let note = format!("#[deprecated(note = {noted:?})]\npub fn old() {{}}\n");
    let bin = BIN.replace("let x = pkg::f();", "let x = pkg::f(); pkg::old();");
    for d in [&a, &b] {
        std::fs::write(d.join("data.txt"), "two!").unwrap();
        std::fs::write(d.join("lib.rs"), format!("{lib}{note}")).unwrap();
        std::fs::write(d.join("bin.rs"), &bin).unwrap();
    }
    let first = check_in_child_store(&a, true, &store, &in_a);
    let reused = check_in_child_store(&b, true, &store, &in_b);
    let cold = check_in_child_store(&b, true, &store, &verify);
    assert!(first.code == 0 && cold.diags.iter().any(|d| d.contains(&noted)), "the note as written: {first:?}, {cold:?}");
    assert_eq!((reused.hits, &reused.diags), (1, &cold.diags), "a diagnostic naming the first worktree's folder: the binary checked again in the copy: {reused:?}, {cold:?}");
    std::fs::remove_dir_all(&a).unwrap();
    std::fs::remove_dir_all(&b).unwrap();
}

/// Warm: every crate unchanged, the stored diagnostics are the check's, nothing is checked; a
/// body edit in the library (its lines moved) checks the library again, not the binary above it.
/// Of the library, only the edited body and the one with a warning (its facts have a position)
/// are checked: the others are replayed from their stored verdicts, whose references, imports
/// and traits used keep `helper` and the imports used. An attribute on a parent module is in
/// every body verdict's key: removed, no body is replayed and the one it allowed warns.
/// Two bodies name one import and one glob's name: the first one checked looks them up, the other
/// takes the memoized answers, and records the uses they went through as well. Edited, the first
/// one stops using them, and the other, replayed, keeps them used (one job: cur_a checks first).
/// A replayed verdict that lacks the uses (a test hook drops them) prints no false warning: the
/// imports it would call unused hold the reports back, the crate's replayed bodies are checked
/// after all, and the candidates clear. With the last uses edited away, the warnings print once.
/// Item text a binary body computes first (the library's generics, bounds and signature, with the
/// library reused, so its own check did not compute them) records its import uses in no body's
/// verdict: the binary's verdicts stored then are the ones a check of every crate makes.
#[test]
fn a_dependency_body_edit_checks_only_that_dependency() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = "use std::collections::HashMap;\nuse std::fmt::Write;\npub fn f() -> u32 { 1 }\nfn helper() -> usize { 2 }\n\
        pub fn uses() -> usize {\n    let mut s = String::new();\n    s.write_str(\"x\").unwrap();\n    HashMap::<u8, u8>::new().len() + helper() + s.len()\n}\n\
        pub fn warned() -> usize { let unused = 1; 2 }\n#[allow(unused_variables)]\npub mod quiet {\n    pub fn hidden() -> usize { let unused = 1; 2 }\n}\n";
    let dir = package("body", &[("lib.rs", lib), ("bin.rs", BIN)]);
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.hits, first.replayed, first.code), (0, 0, 0), "{first:?}");
    assert_eq!(first.diags.len(), 3, "{first:?}");
    let warm = check_in_child(&dir, true, &[]);
    assert!(warm.full && warm.hits == 2, "{warm:?}");
    assert_eq!((&warm.diags, warm.code), (&first.diags, first.code));
    let changed = lib.replace("pub fn f() -> u32 { 1 }", "pub fn f() -> u32 {\n    2\n}")
        .replace("warned() -> usize { let unused", "warned() -> usize {\n    /* moved */ let unused");
    std::fs::write(dir.join("lib.rs"), changed).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &[], "a body edit");
    assert_eq!((reused.hits, reused.replayed, cold.verified), (1, 4, 7), "a body edit: {reused:?}, {cold:?}");
    std::fs::write(dir.join("lib.rs"), lib.replace("#[allow(unused_variables)]\n", "")).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &[], "a parent module's attribute removed");
    // (red/green: the module's body is checked, the others replayed)
    assert_eq!((reused.hits, reused.replayed, cold.verified), (1, 3, 7), "a parent module's attribute removed: {reused:?}, {cold:?}");
    std::fs::remove_dir_all(&dir).unwrap();
    let uses = format!("use std::io::Cursor;\nuse std::sync::*;\n{LIB}pub fn cur_a() -> u64 {{ Cursor::new(Arc::new(1u8)).position() }}\n\
        pub fn cur_b() -> u64 {{ Cursor::new(Arc::new(2u8)).position() }}\n");
    let one = [("RELAX_JOBS", "1")];
    let dir = package("body-uses", &[("lib.rs", &uses), ("bin.rs", BIN)]);
    let first = check_in_child(&dir, true, &one);
    assert_eq!((first.hits, first.code), (0, 0), "{first:?}");
    std::fs::write(dir.join("lib.rs"), uses.replace("Cursor::new(Arc::new(1u8)).position()", "0")).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &one, "the body that looked up an import first edited");
    // replayed: f, unused_in_lib, cur_b; verified: those, cur_a's new verdict, the binary's unused_in_bin and main
    assert_eq!((reused.hits, reused.replayed, cold.verified), (1, 3, 6), "the body that looked up an import first edited: {reused:?}, {cold:?}");
    assert_eq!(reused.rechecked, 0, "no import report waits on a replayed body: {reused:?}");
    std::fs::write(dir.join("lib.rs"), uses.replace("Cursor::new(Arc::new(1u8)).position()", "1")).unwrap();
    let dropped = [("RELAX_JOBS", "1"), ("RELAX_CHECK_REUSE_DROP_USES", "cur_b")];
    let (reused, _) = reused_and_verified(&dir, &dropped, "a replayed verdict without its uses");
    // both imports candidates; f, unused_in_lib and cur_b checked after all
    assert_eq!((reused.replayed, reused.rechecked, reused.cleared), (3, 3, 2), "a replayed verdict without its uses: {reused:?}");
    std::fs::write(dir.join("lib.rs"), uses.replace("Cursor::new(Arc::new(1u8)).position()", "1").replace("Cursor::new(Arc::new(2u8)).position()", "2")).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &one, "the last uses of two imports edited away");
    // f, unused_in_lib and cur_a (stored by the check before) replayed, then checked after all
    assert_eq!((reused.replayed, reused.rechecked, reused.cleared), (3, 3, 0), "the last uses of two imports edited away: {reused:?}");
    assert_eq!(cold.diags.iter().filter(|d| d.contains("unused import")).count(), 2, "{cold:?}");
    std::fs::remove_dir_all(&dir).unwrap();
    let lib = "use std::fmt::Debug;\nuse std::io::Cursor;\npub fn show<T: Debug>(t: T) -> Cursor<T> { Cursor::new(t) }\n";
    let bin = "fn a() -> u64 { pkg::show(1u8).position() }\nfn b() -> u64 { pkg::show(2u8).position() }\nfn main() { a(); b(); }\nfn unused_in_bin() {}\n";
    let dir = package("item-uses", &[("lib.rs", lib), ("bin.rs", bin)]);
    let first = check_in_child(&dir, true, &one);
    assert_eq!((first.hits, first.code, first.diags.len()), (0, 0, 1), "{first:?}");
    // (with a glob import: a change no name shows, so no body verdict of the old interface stands)
    let bin = format!("{bin}pub fn g() {{}}\nuse std::collections::*;\n");
    std::fs::write(dir.join("bin.rs"), &bin).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &one, "the binary's interface edited");
    // checked: the binary's five bodies, `a` computing `show`'s item text first; verified: those and `show`
    assert_eq!((reused.hits, reused.replayed, cold.verified), (1, 0, 6), "the binary's interface edited: {reused:?}, {cold:?}");
    std::fs::write(dir.join("bin.rs"), bin.replace("pkg::show(1u8).position()", "0")).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &one, "the body that computed the library's item text first edited");
    assert_eq!((reused.hits, reused.replayed, cold.verified), (1, 4, 6), "the body that computed the library's item text first edited: {reused:?}, {cold:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The import replay covers the crates checked again; a crate whose verdict is reused is read as a
/// finished one, as rustc reads a dependency's names from its metadata (run.rs). The binary's
/// imports through the library, a single import and a glob of a module whose two globs bring
/// different `Dup`s, resolve as a replay of every crate resolves them when only the binary is
/// checked again, and its uses of `Dup` stay ambiguous.
#[test]
fn a_reused_crate_is_read_as_a_finished_one_by_the_import_replay() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = "pub mod inner { mod a { pub struct Dup; } mod b { pub struct Dup; } pub use a::*; pub use b::*; }\n\
        pub use inner::*;\npub fn f() -> u32 { 1 }\n";
    let bin = "#![warn(ambiguous_glob_imports)]\nuse pkg::inner::Dup as Single;\nuse pkg::inner::*;\n\
        fn main() { let _ = pkg::Dup; let _ = Single; let _ = Dup; let _ = pkg::f(); }\n";
    let dir = package("finished", &[("lib.rs", lib), ("bin.rs", bin)]);
    let first = check_in_child(&dir, true, &[]);
    let ambiguous = |r: &Run| r.diags.iter().filter(|d| d.contains("`Dup` is ambiguous")).count();
    assert!(first.code == 0 && ambiguous(&first) >= 2, "the imports and the uses are the lint: {first:?}");
    std::fs::write(dir.join("bin.rs"), bin.replace("let _ = pkg::f();", "let _ = pkg::f() + 1;")).unwrap();
    let (reused, _) = reused_and_verified(&dir, &[], "the binary edited");
    assert_eq!((reused.hits, ambiguous(&reused)), (1, ambiguous(&first)), "only the binary checked again, its reports as before: {reused:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A public item added to the library, by a name nothing above it can have seen (no glob brings
/// the library's names, no module it sees through globs binds the name): only the library is
/// checked again.
#[test]
fn a_new_pub_item_nothing_can_see_checks_only_its_crate() {
    changed("pubitem", &[("lib.rs", LIB), ("bin.rs", BIN)], &[],
        |d| std::fs::write(d.join("lib.rs"), format!("{LIB}pub fn g() {{}}\n")).unwrap(), &[], 1);
}

/// A glob import brings every name of its module, but a crate's check finds an item only under a
/// name its text writes: an item added there, by a name the crate with the glob does not write,
/// checks only the library again.
#[test]
fn a_new_pub_item_a_glob_brings_named_nowhere_above_checks_only_its_crate() {
    let bin = format!("use pkg::*;\n{BIN}");
    changed("pubglob", &[("lib.rs", LIB), ("bin.rs", &bin)], &[],
        |d| std::fs::write(d.join("lib.rs"), format!("{LIB}pub fn g() {{}}\n")).unwrap(), &[], 1);
}

/// An added item that shadows a name its module's glob import brought (`pkg::g` named the
/// glob's `g`, now the new one): every crate above it is checked again.
#[test]
fn a_new_pub_item_shadowing_a_glob_name_checks_the_crates_above() {
    let lib = format!("pub mod inner {{ pub fn g() -> u32 {{ 1 }} }}\npub use inner::*;\n{LIB}");
    let bin = "fn main() { let x = pkg::f(); let y = pkg::g(); }\nfn unused_in_bin() {}\n";
    changed("pubshadow", &[("lib.rs", &lib), ("bin.rs", bin)], &[],
        |d| std::fs::write(d.join("lib.rs"), format!("{lib}pub fn g() -> u32 {{ 2 }}\n")).unwrap(), &[], 0);
}

/// An added item whose body defines an impl adds more than its name (the impl is global): the
/// crates above it are checked again.
#[test]
fn a_new_pub_item_defining_an_impl_checks_the_crates_above() {
    let lib = format!("{LIB}pub struct W;\n");
    changed("pubimpl", &[("lib.rs", &lib), ("bin.rs", BIN)], &[],
        |d| std::fs::write(d.join("lib.rs"), format!("{lib}pub fn g() {{ impl W {{ pub fn two(&self) -> u32 {{ 2 }} }} }}\n")).unwrap(), &[], 0);
}

/// A changed signature checks again the crates whose text names it.
#[test]
fn a_changed_pub_item_checks_the_crates_above() {
    changed("pubchange", &[("lib.rs", LIB), ("bin.rs", BIN)], &[],
        |d| std::fs::write(d.join("lib.rs"), LIB.replace("-> u32 { 1 }", "-> u64 { 1 }")).unwrap(), &[], 0);
}

/// After a passing check, an edit upstream reports the errors it causes: a changed signature at the
/// unedited use downstream, a private body's at the body, with the crate above it left unchecked.
#[test]
fn an_edit_that_breaks_a_passing_check_reports_its_error() {
    if std::env::var_os(CHILD).is_some() { return; }
    let bin = "fn main() { let x: u32 = pkg::f(); drop(x) }\n";
    let lib = "pub fn f() -> u32 { inner() }\nfn inner() -> u32 { 1 }\n";
    for (name, broken, at, hits) in [
        ("breaksig", "pub fn f() -> u64 { 1 }\nfn inner() -> u32 { 1 }\n", "bin.rs:1:", 0),
        ("breakbody", "pub fn f() -> u32 { inner() }\nfn inner() -> u32 { \"one\" }\n", "lib.rs:2:", 1),
    ] {
        let dir = package(name, &[("lib.rs", lib), ("bin.rs", bin)]);
        let first = check_in_child(&dir, true, &[]);
        assert_eq!((first.hits, first.code), (0, 0), "{first:?}");
        std::fs::write(dir.join("lib.rs"), broken).unwrap();
        let (reused, _) = reused_and_verified(&dir, &[], name);
        assert!(reused.code != 0 && reused.diags.iter().any(|d| d.contains(at) && d.contains("E0308")), "{name}: {reused:?}");
        assert_eq!(reused.hits, hits, "{name}: {reused:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Damaged store files (emptied, cut short, bits flipped throughout) hold no verdicts: the check
/// runs whole, prints what it printed, and leaves a store the next check reuses.
#[test]
fn a_damaged_store_is_checked_past() {
    if std::env::var_os(CHILD).is_some() { return; }
    fn files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
            if e.is_dir() { files(&e, out) } else { out.push(e) }
        }
    }
    let dir = package("damaged", &[("lib.rs", LIB), ("bin.rs", BIN)]);
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.hits, first.code), (0, 0), "{first:?}");
    let damages: [(&str, fn(&mut Vec<u8>)); 3] = [
        ("emptied", |b| b.clear()),
        ("cut short", |b| b.truncate(b.len() / 2)),
        ("flipped", |b| b.iter_mut().step_by(61).for_each(|b| *b ^= 0x10)),
    ];
    for (what, damage) in damages {
        let mut stored = Vec::new();
        files(&dir.join("store"), &mut stored);
        assert!(stored.iter().any(|f| f.metadata().unwrap().len() > 0), "{what}: nothing stored");
        for f in &stored {
            let mut bytes = std::fs::read(f).unwrap();
            damage(&mut bytes);
            std::fs::write(f, bytes).unwrap();
        }
        let run = check_in_child(&dir, true, &[]);
        assert_eq!((&run.diags, run.code, run.hits), (&first.diags, first.code, 0), "{what}: {run:?}");
        let again = check_in_child(&dir, true, &[]);
        assert!(again.full && again.diags == first.diags, "{what}, stored again: {again:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A changed signature no crate above names, a method added to an impl, a doc line: only the
/// library is checked again.
#[test]
fn an_interface_edit_nothing_above_names_checks_only_its_crate() {
    let lib = format!("/// One.\npub fn g() -> u32 {{ 1 }}\npub struct S;\nimpl S {{\n    pub fn one(&self) -> u32 {{ 1 }}\n}}\n{LIB}");
    let bin = "fn main() { let x = pkg::f(); let y = pkg::S.one(); }\nfn unused_in_bin() {}\n";
    let files = [("lib.rs", lib.as_str()), ("bin.rs", bin)];
    changed("ifsig", &files, &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("g() -> u32 { 1 }", "g() -> u64 { 1 }")).unwrap(), &[], 1);
    changed("ifmethod", &files, &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("impl S {\n", "impl S {\n    pub fn two(&self) -> u32 { 2 }\n")).unwrap(), &[], 1);
    changed("ifdoc", &files, &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("/// One.", "/// One, and more.\n/// A second line.")).unwrap(), &[], 1);
}

/// A verdict that stood after an interface change is stored with that interface: the next change
/// is compared against it.
#[test]
fn a_verdict_that_stood_is_checked_against_the_next_change() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = format!("pub fn g() -> u32 {{ 1 }}\n{LIB}");
    let dir = package("stood", &[("lib.rs", &lib), ("bin.rs", BIN)]);
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.hits, first.code), (0, 0), "{first:?}");
    let lib = lib.replace("g() -> u32", "g() -> u64");
    std::fs::write(dir.join("lib.rs"), &lib).unwrap();
    let stood = check_in_child(&dir, true, &[]);
    assert_eq!((stood.hits, &stood.diags), (1, &first.diags), "{stood:?}");
    std::fs::write(dir.join("lib.rs"), lib.replace("f() -> u32", "f() -> u64")).unwrap();
    let sig = check_in_child(&dir, true, &[]);
    let cold = check_in_child(&dir, false, &[]);
    assert_eq!((&sig.diags, sig.code, sig.hits), (&cold.diags, cold.code, 0), "reused {sig:?}, cold {cold:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Never stale: an auto trait through a private field. `Arc` to `Rc` in a private field of a pub
/// struct makes it not `Send` for a binary that names only a fn returning it.
#[test]
fn a_private_field_changing_an_auto_trait_checks_the_crates_above() {
    let lib = "pub struct S { inner: std::sync::Arc<u32> }\npub fn make() -> S { S { inner: std::sync::Arc::new(1) } }\nimpl S { pub fn get(&self) -> u32 { *self.inner } }\nfn unused_in_lib() {}\n";
    let bin = "fn needs_send<T: Send>(_: T) {}\nfn main() { needs_send(pkg::make()); }\nfn unused_in_bin() {}\n";
    changed("autotrait", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("std::sync::Arc", "std::rc::Rc")).unwrap(), &[], 0);
}

/// Never stale: a trait impl that inference and method resolution find for code that names only
/// the fns around the type. `impl From<A> for B` gone: `take_b(make_a().into())` fails; `impl
/// Display` gone: `format!("{}", make())` fails. An impl added for a type nothing above names
/// checks only the library.
#[test]
fn a_trait_impl_change_checks_the_crates_that_select_it() {
    let lib = "pub struct A;\npub struct B;\nimpl From<A> for B { fn from(_: A) -> B { B } }\npub fn make_a() -> A { A }\npub fn take_b(_: B) {}\nfn unused_in_lib() {}\n";
    let bin = "fn main() { pkg::take_b(pkg::make_a().into()); }\nfn unused_in_bin() {}\n";
    changed("fromimpl", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("impl From<A> for B { fn from(_: A) -> B { B } }\n", "")).unwrap(), &[], 0);
    let lib = "pub struct D;\nimpl std::fmt::Display for D { fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str(\"d\") } }\npub fn make() -> D { D }\nfn unused_in_lib() {}\n";
    let bin = "fn main() { let s = format!(\"{}\", pkg::make()); }\nfn unused_in_bin() {}\n";
    changed("displayimpl", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("impl std::fmt::Display for D { fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str(\"d\") } }\n", "")).unwrap(), &[], 0);
    let lib = format!("pub struct Q;\n{LIB}");
    changed("cloneimpl", &[("lib.rs", &lib), ("bin.rs", BIN)], &[], |d| std::fs::write(d.join("lib.rs"), format!("{lib}impl Clone for Q {{ fn clone(&self) -> Q {{ Q }} }}\n")).unwrap(), &[], 1);
}

/// Never stale: blanket impls and coherence. A blanket impl gone: `5u8.hi()` through a glob (the
/// binary writes the method's name only) fails; a blanket impl added overlaps the binary's own impl.
#[test]
fn a_blanket_impl_change_checks_the_crates_above() {
    let lib = "pub trait Hi { fn hi(&self) -> u32 { 1 } }\nimpl<X: Copy> Hi for X {}\nfn unused_in_lib() {}\n";
    let bin = "use pkg::*;\nfn main() { let _ = 5u8.hi(); }\nfn unused_in_bin() {}\n";
    changed("blanket", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("impl<X: Copy> Hi for X {}\n", "")).unwrap(), &[], 0);
    let lib = "pub trait T {}\nfn unused_in_lib() {}\n";
    let bin = "struct Mine;\nimpl pkg::T for Mine {}\nfn main() { let _ = Mine; }\nfn unused_in_bin() {}\n";
    changed("overlap", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), format!("{lib}impl<X> T for X {{}}\n")).unwrap(), &[], 0);
}

/// Never stale: a const value and a type's size used in the binary's const and array length; a
/// const's value whose interface text stays as it was: the statics' initializers it reads, and the
/// line it is written on (caller_location, directly or through a `#[track_caller]` const fn) below
/// a body that gains a line.
#[test]
fn a_const_value_or_size_change_checks_the_crates_above() {
    let lib = "pub const N: usize = 4;\nfn unused_in_lib() {}\n";
    let bin = "const M: usize = pkg::N * 2;\nfn main() { let a: [u8; M] = [0; 8]; let _ = a; }\nfn unused_in_bin() {}\n";
    changed("constval", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("= 4;", "= 5;")).unwrap(), &[], 0);
    let lib = "pub struct S { pub a: u32 }\nfn unused_in_lib() {}\n";
    let bin = "const SZ: usize = std::mem::size_of::<pkg::S>();\nfn main() { let a: [u8; SZ] = [0; 4]; let _ = a; }\nfn unused_in_bin() {}\n";
    changed("typesize", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("pub a: u32 }", "pub a: u32, pub b: u32 }")).unwrap(), &[], 0);
    // (two statics trading initializers: the set of initializers stays as it was)
    let lib = "static S: usize = 4;\npub static T: usize = 5;\npub const N: usize = S;\nfn unused_in_lib() {}\n";
    let bin = "fn main() { let a: [u8; pkg::N] = [0; 4]; let _ = a; }\nfn unused_in_bin() {}\n";
    changed("staticval", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("S: usize = 4;\npub static T: usize = 5;", "S: usize = 5;\npub static T: usize = 4;")).unwrap(), &[], 0);
    let bin = "fn main() { let a: [u8; pkg::N] = [0; 2]; let _ = a; }\nfn unused_in_bin() {}\n";
    let lib = "fn unused_in_lib() {}\npub const N: usize = core::panic::Location::caller().line() as usize;\n";
    changed("callerline", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("{}", "{\n}")).unwrap(), &[], 0);
    let lib = "#[track_caller]\npub const fn line_here() -> usize { core::panic::Location::caller().line() as usize }\nfn unused_in_lib() {}\npub const N: usize = line_here() - 2;\n";
    changed("trackcaller", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("lib() {}", "lib() {\n}")).unwrap(), &[], 0);
}

/// One library edit that leaves its interface text as it was (`from` to `to`: lines added in a
/// plain fn body), after a clean first check: the check after it prints what a check of every
/// crate prints, with `error` (a code) among it when one is given and clean otherwise. Returns
/// the reusing check.
fn line_shift(name: &str, lib: &str, bin: &str, (from, to): (&str, &str), error: Option<&str>) -> Run {
    let dir = package(name, &[("lib.rs", lib), ("bin.rs", bin)]);
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.hits, first.code), (0, 0), "{name}: {first:?}");
    assert_eq!(lib.matches(from).count(), 1, "{name}: the edit's place");
    std::fs::write(dir.join("lib.rs"), lib.replace(from, to)).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &[], name);
    match error {
        Some(e) => assert!(cold.code != 0 && cold.diags.iter().any(|d| d.contains(e)), "{name}: the check of every crate reports {e}: {cold:?}"),
        None => assert_eq!(cold.code, 0, "{name}: {cold:?}"),
    }
    std::fs::remove_dir_all(&dir).unwrap();
    reused
}

/// A `#[track_caller] const fn` that only panics with its caller's location (`relax_api::assume`),
/// and a constant that only asserts, read no position: lines added in a body above their uses
/// leave the binary's verdict standing, and the library's other bodies are replayed.
#[test]
fn incr1_panic_only_track_caller_const_fn_does_not_invalidate_downstream_or_body_replay() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = "#[track_caller]\npub const fn assume(cond: bool) { debug_assert!(cond, \"nope\"); }\npub fn a() -> u32 { 1 }\n\
        const _: () = assert!(1 + 1 == 2);\npub const HOLDS: () = assume(true);\npub fn b() -> u32 { 2 }\npub fn c() -> u32 { 3 }\nfn unused_in_lib() {}\n";
    let bin = "const _: () = pkg::assume(true);\nfn main() { let _ = pkg::a() + pkg::b() + pkg::c(); }\nfn unused_in_bin() {}\n";
    let reused = line_shift("incr1-assume", lib, bin, ("a() -> u32 { 1 }", "a() -> u32 {\n\n 1 }"), None);
    assert_eq!(reused.hits, 1, "the binary's verdict stands: {reused:?}");
    assert!(reused.replayed >= 2, "`b` and `c` are replayed: {reused:?}");
}

/// The same in the crate that is edited: with `assume` called in a body and a constant that
/// asserts below the edit, lines added in one body leave the other bodies' verdicts standing.
#[test]
fn incr1_leaf_line_insert_replays_unmodified_bodies_with_assume_in_dep() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = "#[track_caller]\npub const fn assume(cond: bool) { debug_assert!(cond); }\nfn unused_in_lib() {}\n";
    let bin = "fn f1() -> u32 { 1 }\nfn f2() -> u32 { pkg::assume(true); 2 }\nfn f3() -> u32 { 3 }\nfn f4() -> u32 { 4 }\nfn f5() -> u32 { 5 }\n\
        const _: () = assert!(true);\nconst _: () = pkg::assume(true);\nfn main() { let _ = f1() + f2() + f3() + f4() + f5(); }\nfn unused_in_bin() {}\n";
    let dir = package("incr1-leaf", &[("lib.rs", lib), ("bin.rs", bin)]);
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.hits, first.code), (0, 0), "{first:?}");
    std::fs::write(dir.join("bin.rs"), bin.replace("f1() -> u32 { 1 }", "f1() -> u32 {\n\n\n 1 }")).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &[], "lines added in a body of the binary");
    assert_eq!((reused.hits, cold.code), (1, 0), "the library's verdict stands: {reused:?}, {cold:?}");
    assert!(reused.replayed >= 4, "`f2` to `f5` are replayed: {reused:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Never stale: a constant that is its own line, by `line!()` and by `Location::caller()`, below a
/// body that gains a line: the binary above is checked again and fails. Above a body that gains
/// lines the constant did not move: the binary's verdict stands.
#[test]
fn incr1_const_line_macro_and_location_caller_still_invalidate() {
    if std::env::var_os(CHILD).is_some() { return; }
    let bin = "fn main() { let a: [u8; 2] = [0u8; pkg::N]; let _ = a; }\nfn unused_in_bin() {}\n";
    let lib = "fn pad() {}\npub const N: usize = const { line!() as usize };\n";
    let reused = line_shift("incr1-line", lib, bin, ("pad() {}", "pad() {\n}"), Some("E0308"));
    assert_eq!(reused.hits, 0, "line!() below the edit: {reused:?}");
    let lib = "fn pad() {}\npub const N: usize = const { core::panic::Location::caller().line() as usize };\n";
    let reused = line_shift("incr1-caller", lib, bin, ("pad() {}", "pad() {\n}"), Some("E0308"));
    assert_eq!(reused.hits, 0, "Location::caller() below the edit: {reused:?}");
    let lib = "pub const N: usize = core::panic::Location::caller().line() as usize + 1;\npub fn below() -> u32 { 1 }\nfn unused_in_lib() {}\n";
    let reused = line_shift("incr1-above", lib, bin, ("below() -> u32 { 1 }", "below() -> u32 {\n\n 1 }"), None);
    assert_eq!(reused.hits, 1, "Location::caller() above the edit: {reused:?}");
}

/// Never stale: the line read through a `#[track_caller] const fn` that only calls another one,
/// and through a `use .. as` name of one whose reading panics past a line.
#[test]
fn incr1_transitive_and_aliased_track_caller_const_fn_invalidates() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = "#[track_caller]\nconst fn inner() -> usize { core::panic::Location::caller().line() as usize }\n\
        #[track_caller]\npub const fn outer() -> usize { inner() }\nfn pad() {}\npub const N: usize = outer() - 4;\n";
    let bin = "fn main() { let a: [u8; 2] = [0u8; pkg::N]; let _ = a; }\nfn unused_in_bin() {}\n";
    let reused = line_shift("incr1-transitive", lib, bin, ("pad() {}", "pad() {\n}"), Some("E0308"));
    assert_eq!(reused.hits, 0, "through a tracked fn that calls a tracked fn: {reused:?}");
    let lib = "#[track_caller]\npub const fn gate_line() { if core::panic::Location::caller().line() > 5 { panic!(\"moved\"); } }\n\
        use gate_line as check_pos;\nfn pad() {}\nconst _: () = check_pos();\n";
    let reused = line_shift("incr1-alias", lib, "fn main() {}\nfn unused_in_bin() {}\n", ("pad() {}", "pad() {\n\n}"), Some("E0080"));
    assert_eq!(reused.hits, 0, "through an alias of a tracked fn: {reused:?}");
}

/// Never stale: a plain fn body whose anonymous constant is its line. No byte of the body
/// changes when a body above it gains a line: its stored verdict is not replayed.
#[test]
fn incr1_plain_fn_anon_const_location_caller_does_not_falsely_replay() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = "pub fn f() -> u32 { 1 }\npub fn b() { let _: [u8; 2] = [0u8; const { core::panic::Location::caller().line() as usize }]; }\nfn unused_in_lib() {}\n";
    let reused = line_shift("incr1-anon", lib, BIN, ("f() -> u32 { 1 }", "f() -> u32 {\n 1 }"), Some("E0308"));
    assert!(reused.code != 0, "the moved body is checked again: {reused:?}");
}

/// Never stale: a body that returns `impl Trait` is interface text, and the line it reads is in
/// the type the binary sees.
#[test]
fn incr1_rpit_body_location_caller_invalidates_downstream() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = "fn pad() {}\npub fn arr() -> impl Sized { [0u8; core::panic::Location::caller().line() as usize] }\n";
    let bin = "const fn size_of_ret<T>(_: fn() -> T) -> usize { std::mem::size_of::<T>() }\nconst _: () = assert!(size_of_ret(pkg::arr) == 2);\nfn main() {}\nfn unused_in_bin() {}\n";
    let reused = line_shift("incr1-rpit", lib, bin, ("pad() {}", "pad() {\n}"), Some("E0080"));
    assert_eq!(reused.hits, 0, "the binary is checked again: {reused:?}");
}

/// Never stale: a `macro_rules!` change reaching the binary through its expansion: the items it
/// expands to, and a fn its expansion calls that the binary's text does not name.
#[test]
fn a_macro_change_checks_the_crates_its_expansions_reach() {
    let lib = "#[macro_export]\nmacro_rules! make { () => { pub fn made() -> u32 { 1 } } }\nfn unused_in_lib() {}\n";
    let bin = "pkg::make!();\nfn main() { let x: u32 = made(); let _ = x; }\nfn unused_in_bin() {}\n";
    changed("macroitems", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("-> u32 { 1 }", "-> u64 { 1 }")).unwrap(), &[], 0);
    let lib = "pub fn helper() -> u32 { 1 }\n#[macro_export]\nmacro_rules! call { () => { $crate::helper() } }\nfn unused_in_lib() {}\n";
    let bin = "fn main() { let x: u32 = pkg::call!(); let _ = x; }\nfn unused_in_bin() {}\n";
    changed("macrocall", &[("lib.rs", lib), ("bin.rs", bin)], &[], |d| std::fs::write(d.join("lib.rs"), lib.replace("helper() -> u32 { 1 }", "helper() -> u64 { 1 }")).unwrap(), &[], 0);
}

/// The parent module declaration is unchanged: the attribute and its cache input
/// belong to the child file. A fresh process must see both removal and restoration.
#[test]
fn child_inner_macro_use_edits_invalidate_cached_scope() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = "mod defs;\nmod user { pub fn f() -> u32 { value!() } }\npub use user::f;\n";
    let defs = "#![cfg_attr(all(), macro_use)]\nmacro_rules! value { () => { 7u32 }; }\n";
    let dir = package("inner-macro-use", &[("lib.rs", lib), ("defs.rs", defs), ("bin.rs", "fn main() { let _ = pkg::f(); }\n")]);
    let cache = dir.join("cache").to_string_lossy().into_owned();
    let env = [("RELAX_CACHE_DIR", cache.as_str())];
    let first = check_in_child(&dir, true, &env);
    assert_eq!(first.code, 0, "{first:?}");
    let warm = check_in_child(&dir, true, &env);
    assert!(warm.code == 0 && warm.full, "{warm:?}");
    // The same-length child edit changes only whether macro_use is configured.
    std::fs::write(dir.join("defs.rs"), defs.replace("all()", "any()")).unwrap();
    let removed = check_in_child(&dir, true, &env);
    let cold_cache = dir.join("cold-cache").to_string_lossy().into_owned();
    let cold = check_in_child(&dir, false, &[("RELAX_CACHE_DIR", cold_cache.as_str())]);
    assert_ne!(cold.code, 0, "the macro must no longer escape: {cold:?}");
    assert_eq!((&removed.diags, removed.code), (&cold.diags, cold.code), "{removed:?} vs {cold:?}");
    std::fs::write(dir.join("defs.rs"), defs).unwrap();
    let restored = check_in_child(&dir, true, &env);
    assert_eq!(restored.code, 0, "{restored:?}");
    let warm_again = check_in_child(&dir, true, &env);
    assert!(warm_again.code == 0 && warm_again.full, "{warm_again:?}");
    assert_eq!(std::fs::read_to_string(dir.join("lib.rs")).unwrap(), lib);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A feature is in the crate's cfg: flipped, the library (and so the binary) is checked again.
#[test]
fn a_feature_flip_checks_again() {
    changed("feature", &[("lib.rs", &format!("{LIB}#[cfg(feature = \"x\")]\nfn gated() {{}}\n")), ("bin.rs", BIN)], &[], |_| {}, &[("RELAX_CHECK_REUSE_FEATURES", "x")], 0);
}

/// An `env!` value is a late input of the library: changed, it and the binary are checked again.
#[test]
fn an_env_value_change_checks_again() {
    let lib = format!("{LIB}pub const V: &str = env!(\"CHECK_REUSE_V\");\n");
    changed("env", &[("lib.rs", &lib), ("bin.rs", BIN)], &[("CHECK_REUSE_V", "a")], |_| {}, &[("CHECK_REUSE_V", "b")], 0);
}

/// An `include_str!` file is a late input: edited, the crates reading it are checked again.
/// Undoing the edit reuses the verdicts stored for its earlier value.
#[test]
fn an_included_file_edit_checks_again() {
    let lib = format!("{LIB}pub const T: &str = include_str!(\"data.txt\");\n");
    changed("include", &[("lib.rs", &lib), ("bin.rs", BIN), ("data.txt", "one")], &[], |d| std::fs::write(d.join("data.txt"), "two").unwrap(), &[], 0);
    if std::env::var_os(CHILD).is_some() { return; }
    let dir = package("include-undo", &[("lib.rs", &lib), ("bin.rs", BIN), ("data.txt", "one")]);
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.hits, first.code), (0, 0), "{first:?}");
    std::fs::write(dir.join("data.txt"), "two").unwrap();
    let edited = check_in_child(&dir, true, &[]);
    assert_eq!(edited.hits, 0, "{edited:?}");
    std::fs::write(dir.join("data.txt"), "one").unwrap();
    let undone = check_in_child(&dir, true, &[]);
    assert!(undone.full && undone.hits == 2, "undoing a late input's change finds the verdicts of its earlier value: {undone:?}");
    assert_eq!((&undone.diags, undone.code), (&first.diags, first.code));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A late input only a hole body reads (a fn body no caller's check sees: not const, not async, no
/// `impl Trait` return) is the library's own: changed, the library is checked again, not the
/// binary above it, and the body that read it is checked again too (its stored verdict rests on
/// the value: here the length in an `include_bytes!` literal's type). Read in a const fn's body, or
/// by an item as well (the hole's read of the same file does not hide it), it reaches the binary,
/// whose array length rests on it (the other bodies other crates' checks see:
/// a_late_input_a_body_other_checks_see_checks_them_again).
/// A body that includes a file (`include!`) has no stored verdict: an edit of another body of its
/// crate replays the others, and checks it again. The package's variable is an ordinary one: every
/// `RELAX_*` variable steers the whole check (env_key).
#[test]
fn a_late_input_only_a_body_reads_checks_only_its_crate() {
    let hole = format!("{LIB}pub fn g() -> usize {{\n    let a: &[u8; 3] = include_bytes!(\"data.txt\");\n    a.len() + env!(\"CHECK_REUSE_V\").len()\n}}\n");
    changed("late-hole", &[("lib.rs", &hole), ("bin.rs", BIN), ("data.txt", "one")], &[("CHECK_REUSE_V", "a")],
        |d| std::fs::write(d.join("data.txt"), "four").unwrap(), &[("CHECK_REUSE_V", "b")], 1);
    let konst = format!("{LIB}pub const fn g() -> usize {{ env!(\"CHECK_REUSE_V\").len() }}\n");
    let bin = "fn main() { let x = pkg::f(); let a: [u8; pkg::g()] = [0; 1]; }\nfn unused_in_bin() {}\n";
    changed("late-const-fn", &[("lib.rs", &konst), ("bin.rs", bin)], &[("CHECK_REUSE_V", "a")], |_| {}, &[("CHECK_REUSE_V", "bb")], 0);
    let both = format!("{LIB}pub const N: usize = include!(\"n.in\");\npub fn g() -> usize {{ include_str!(\"n.in\").len() }}\n");
    let bin = "fn main() { let x = pkg::f(); let a: [u8; pkg::N] = [0; 1]; }\nfn unused_in_bin() {}\n";
    changed("late-both", &[("lib.rs", &both), ("bin.rs", bin), ("n.in", "1")], &[], |d| std::fs::write(d.join("n.in"), "2").unwrap(), &[], 0);
    if std::env::var_os(CHILD).is_some() { return; }
    let inc = format!("{LIB}pub fn h() -> usize {{\n    include!(\"n.in\")\n}}\npub fn k() -> usize {{ 1 }}\n");
    let dir = package("late-include", &[("lib.rs", &inc), ("bin.rs", BIN), ("n.in", "1")]);
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.hits, first.replayed), (0, 0), "{first:?}");
    std::fs::write(dir.join("lib.rs"), inc.replace("pub fn k() -> usize { 1 }", "pub fn k() -> usize { 2 }")).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &[], "a body edit beside an include!");
    // the library checked, the binary reused; of the library's bodies f and unused_in_lib are
    // replayed (k was edited, h includes a file); verified: those two, k's verdict the reused
    // check stored, and both the binary's unused_in_bin and main (owner-relative positions now store)
    assert_eq!((reused.hits, reused.replayed, cold.verified), (1, 2, 5), "a body edit beside an include!: {reused:?}, {cold:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A late input read in a body another crate's check can see stays in the keys of the crates above
/// (sip.rs LATE_HOLE, parser.rs anon_const): edited, the binary is checked again too, for an opaque
/// return type's body (its hidden type holds the array's length), an async fn's, and a constant in
/// a fn body (an array length, an inline const). A const fn's body:
/// a_late_input_only_a_body_reads_checks_only_its_crate.
#[test]
fn a_late_input_a_body_other_checks_see_checks_them_again() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = format!("{LIB}pub fn bytes() -> impl Sized {{ *include_bytes!(\"data.txt\") }}\n\
        pub async fn later() -> usize {{ env!(\"CHECK_REUSE_V\").len() }}\n\
        pub fn sized() -> usize {{\n    let a: [u8; include_str!(\"n.txt\").len()] = [0; 3];\n    a.len() + const {{ env!(\"CHECK_REUSE_W\").len() }}\n}}\n");
    let dir = package("late-seen", &[("lib.rs", &lib), ("bin.rs", BIN), ("data.txt", "one"), ("n.txt", "abc")]);
    let mut env = [("CHECK_REUSE_V", "a"), ("CHECK_REUSE_W", "a")];
    let first = check_in_child(&dir, true, &env);
    assert_eq!((first.hits, first.code), (0, 0), "{first:?}");
    std::fs::write(dir.join("data.txt"), "four").unwrap();
    let (reused, _) = reused_and_verified(&dir, &env, "an opaque return type's body");
    assert_eq!(reused.hits, 0, "an opaque return type's body: {reused:?}");
    env[0].1 = "bb";
    let (reused, _) = reused_and_verified(&dir, &env, "an async fn's body");
    assert_eq!(reused.hits, 0, "an async fn's body: {reused:?}");
    std::fs::write(dir.join("n.txt"), "xyz").unwrap();
    let (reused, _) = reused_and_verified(&dir, &env, "an array length in a fn body");
    assert_eq!(reused.hits, 0, "an array length in a fn body: {reused:?}");
    env[1].1 = "bb";
    let (reused, _) = reused_and_verified(&dir, &env, "an inline const in a fn body");
    assert_eq!(reused.hits, 0, "an inline const in a fn body: {reused:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A build script's output (code `include!`d from OUT_DIR, at item position): edited, its warnings
/// are the new code's. Its text is the library's interface text: the binary, which names none of
/// its items, is not checked again; one whose array length names a changed const is.
#[test]
fn a_build_output_edit_checks_again() {
    let lib = format!("{LIB}include!(concat!(env!(\"CHECK_REUSE_OUT\"), \"/gen.rs\"));\n");
    let changed_out = |d: &std::path::Path| std::fs::write(d.join("gen.rs"), "fn generated_two() {}\n").unwrap();
    // (the package's folder stands for OUT_DIR)
    let out = std::env::temp_dir().join(format!("relax-check-reuse-buildout-{}", std::process::id())).display().to_string();
    changed("buildout", &[("lib.rs", &lib), ("bin.rs", BIN), ("gen.rs", "fn generated_one() {}\n")], &[("CHECK_REUSE_OUT", &out)], changed_out, &[("CHECK_REUSE_OUT", &out)], 1);
    let lib = format!("{LIB}include!(\"gen.rs\");\n");
    let bin = "fn main() { let x = pkg::f(); let a: [u8; pkg::N] = [0; 1]; }\nfn unused_in_bin() {}\n";
    changed("buildout-const", &[("lib.rs", &lib), ("bin.rs", bin), ("gen.rs", "pub const N: usize = 1;\n")], &[],
        |d| std::fs::write(d.join("gen.rs"), "pub const N: usize = 2;\n").unwrap(), &[], 0);
}

/// A command-line lint level is in every key: set, every crate is checked again under it.
#[test]
fn a_lint_flag_checks_again() {
    changed("lintflag", &[("lib.rs", LIB), ("bin.rs", BIN)], &[], |_| {}, &[("RELAX_LINT_FLAGS", "-A dead_code")], 0);
}

/// How a check runs is no part of its keys (check_reuse.rs RUN_RESOURCE_VARS): a store filled under
/// one owner and job count serves a check under another, and one made as a `check -p` command's
/// package, every verdict reused. A `RELAX_*` variable the keys do not know still checks again.
#[test]
fn a_store_serves_another_owner_and_job_count() {
    if std::env::var_os(CHILD).is_some() { return; }
    let dir = package("runner", &[("lib.rs", LIB), ("bin.rs", BIN)]);
    let first = check_in_child(&dir, true, &[("RELAX_JOBS", "1"), ("RELAX_RUN_OWNER", "L1")]);
    assert_eq!(first.hits, 0, "{first:?}");
    let other = [("RELAX_JOBS", "3"), ("RELAX_RUN_OWNER", "L2"), ("RELAX_CHECK_GROUP", "4242"), ("RELAX_CHECK_REMARKS", "1")];
    let (reused, _) = reused_and_verified(&dir, &other, "another owner and job count");
    assert!(reused.full && reused.hits == 2, "a store one owner and job count filled serves another: {reused:?}");
    let unknown = check_in_child(&dir, true, &[other[0], other[1], other[2], other[3], ("RELAX_CHECK_KEY_PROBE", "1")]);
    assert_eq!(unknown.hits, 0, "a RELAX_* variable the keys do not know checks again: {unknown:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Under `-D warnings` a warning fails the check: nothing is stored, the next check checks all.
#[test]
fn a_check_denying_its_warnings_stores_nothing() {
    changed("denywarn", &[("lib.rs", LIB), ("bin.rs", BIN)], &[("RELAX_LINT_FLAGS", "-D warnings")], |_| {}, &[("RELAX_LINT_FLAGS", "-D warnings")], 0);
}

const EARLY_CHILD: &str = "RELAX_CHECK_EARLY_CHILD";

/// In a child (EARLY_CHILD names the package folder): `makepad check --workspace early_pkg` there,
/// as the command line runs it (run.rs: the early record before the load).
#[test]
fn early_child() {
    let Some(dir) = std::env::var_os(EARLY_CHILD).map(std::path::PathBuf::from) else { return };
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    std::env::set_current_dir(&dir).unwrap();
    let sess = std::sync::Arc::new(crate::Session::default());
    let code = crate::run::cmd_run(&sess, &["--check".to_string(), "--workspace".to_string(), "early_pkg".to_string()]);
    eprintln!("early child exit {code}");
}

/// The early record (check_reuse.rs Early) stands only while the load's graph certificate does:
/// a check after an edit that keeps the file's size and mtime prints a fresh verdict, as does one
/// after a late input (an include_str! file) changed; with nothing changed the record is printed,
/// the one a check that checked crates and stored all their verdicts left (cold, after an edit).
#[test]
fn early_replay_throttles_stamp_used() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some() { return; }
    let lib = "const DATA: &str = include_str!(\"data.txt\");\nconst _: () = assert!(DATA.len() == 2);\nfn unused_a() {}\n";
    let dir = package("early", &[("Cargo.toml", "[package]\nname = \"early_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n"), ("lib.rs", lib), ("data.txt", "ok")]);
    // (a certificate records a file's stat only once the file has been quiet that long)
    std::thread::sleep(std::time::Duration::from_nanos(crate::vfs::STAT_RACY_NS + 300_000_000));
    let check = || {
        // the child's workspace is the package folder it runs in: never the one an overlay run of
        // this test names (RELAX_WORKSPACE, the lease's virtual source root); the early record
        // lives in the code cache, its own here, which a run of the suite with the cache off
        // (RELAX_CACHE=off) does not turn off for the child
        let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "check_reuse_tests::early_child", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(EARLY_CHILD, &dir).env("RELAX_CACHE_DIR", dir.join("cache")).env("RELAX_CHECK_TIMES", "1")
            .env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_WORKSPACE").env_remove("RELAX_CACHE"));
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
        let code = stderr.lines().find_map(|l| l.strip_prefix("early child exit ")).map(|c| c.parse::<i32>().unwrap());
        let diags: Vec<String> = stderr.lines().filter(|l| l.contains(": warning: ") || l.contains(": error") || l.contains(": E0")).map(str::to_string).collect();
        let replayed = stderr.lines().any(|l| l.starts_with("relax check: early record (") && l.ends_with(": current"));
        (code, diags, replayed, stderr.into_owned())
    };
    let named = |diags: &[String], name: &str| diags.iter().any(|d| d.contains(name));
    let cold = check();
    assert!(cold.0 == Some(0) && named(&cold.1, "unused_a") && !cold.2, "{}", cold.3);
    // The cold record starts the throttle window. Age its verdict store without touching the marker.
    let cache = dir.join("cache").join("cache");
    let verdict = crate::store::stores_with_prefix(&cache, "check-").into_iter()
        .find(|p| p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.strip_prefix("check-"))
            .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))).unwrap();
    let verdict = crate::store::current_existing(&verdict).unwrap();
    let marker = std::fs::read_dir(&cache).unwrap().flatten().map(|e| e.path())
        .find(|p| p.file_name().and_then(|s| s.to_str()).is_some_and(|s| s.starts_with("check-early-") && s.ends_with(".stamp"))).unwrap();
    let age = |p: &std::path::Path| std::fs::metadata(p).unwrap().modified().unwrap();
    let hour = std::time::Duration::from_secs(3600);
    let old = std::time::SystemTime::now() - 2 * hour;
    let backdate = |p: &std::path::Path| std::fs::File::options().write(true).open(p).unwrap().set_modified(old).unwrap();
    backdate(&verdict);
    let before = (age(&verdict), age(&marker));
    let early = check();
    assert!(early.0 == Some(0) && early.1 == cold.1 && early.2, "the early record is printed: {}", early.3);
    assert_eq!((age(&verdict), age(&marker)), before, "early replay leaves both timestamps alone inside the window");
    backdate(&marker);
    let expired = check();
    assert!(expired.0 == Some(0) && expired.1 == cold.1 && expired.2, "{}", expired.3);
    assert!(age(&verdict) > old + hour && age(&marker) > old + hour, "early replay refreshes an expired window");
    // a late input changed: checked again (the assertion fails)
    std::fs::write(dir.join("data.txt"), "bad").unwrap();
    let late = check();
    assert!(late.0 != Some(0) && !late.2 && late.1.iter().any(|d| d.contains("E0080")), "{}", late.3);
    std::fs::write(dir.join("data.txt"), "ok").unwrap();
    let back = check();
    assert!(back.0 == Some(0) && back.1 == cold.1, "{}", back.3);
    // same size, mtime restored: the stat differs in its ctime only
    let path = dir.join("lib.rs");
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::fs::write(&path, lib.replace("unused_a", "unused_b")).unwrap();
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, lib.len());
    let fresh = check();
    assert!(fresh.0 == Some(0) && !fresh.2 && named(&fresh.1, "unused_b") && !named(&fresh.1, "unused_a"), "a fresh verdict: {}", fresh.3);
    // the check after the edit stored its output as the early record
    let again = check();
    assert!(again.0 == Some(0) && again.1 == fresh.1 && again.2, "the edit's early record is printed: {}", again.3);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Generic parameters a constant may not name (rustc 1.100, the round-34 corpus case without its
/// type error): `makepad check` prints rustc's errors, each once -- uncoded where rustc's are, no
/// load summary repeating the checked crate's own, and nothing more where rustc resolves the path
/// to an error (no E0425 for the name, no E0277 for `Self`, no E0080 for the discriminant).
#[test]
fn generic_parameters_in_constants_are_rustcs_errors_once() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some() { return; }
    let lib = "#![allow(dead_code)]\nstruct A<const N: usize>;\n\
        fn arithmetic<const N: usize>() -> [u8; N + 1] { loop {} }\n\
        fn type_param<T>() -> [u8; std::mem::size_of::<T>()] { loop {} }\n\
        fn nested_braces<const N: usize>() -> A<{ { N } }> { loop {} }\n\
        fn repeat_const<const N: usize>() { let _ = [0; N + 1]; }\n\
        struct DefaultOp<const N: usize, const M: usize = { N + 1 }>;\n\
        struct Forward<const N: usize = M, const M: usize = 2>;\n\
        struct ParamType<T, const N: T>(T);\n\
        trait Tr { fn f() -> [u8; std::mem::size_of::<Self>()]; }\n\
        enum E<const N: usize> { A = N as isize }\n\
        const fn id<const N: usize>() -> usize { N }\n\
        fn nested_arg<const N: usize>() -> [u8; id::<N>()] { loop {} }\n";
    let dir = package("constparams", &[("Cargo.toml", "[package]\nname = \"early_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n"), ("lib.rs", lib)]);
    let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "check_reuse_tests::early_child", "--nocapture", "--test-threads=1", "--format=terse"])
        .env(EARLY_CHILD, &dir).env("RELAX_CACHE_DIR", dir.join("cache"))
        .env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_WORKSPACE").env_remove("RELAX_CACHE"));
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
    let code = stderr.lines().find_map(|l| l.strip_prefix("early child exit ")).map(|c| c.parse::<i32>().unwrap());
    assert!(code.is_some_and(|c| c != 0), "the check fails: {stderr}");
    // every error line, as (line, column, message): `lib.rs:L:C: message`
    let mut errors: Vec<(u32, u32, String)> = stderr.lines().filter(|l| !l.contains(": warning: ")).filter_map(|l| {
        let (_, rest) = l.split_once("lib.rs:")?;
        let mut it = rest.splitn(3, ':');
        Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next()?.trim_start().to_string()))
    }).collect();
    errors.sort();
    // rustc's, at rustc's positions
    let op = "error: generic parameters may not be used in const operations";
    let expected: Vec<(u32, u32, String)> = [
        (3, 41, op), (4, 48, op), (5, 45, op), (6, 49, op), (7, 53, op),
        (8, 33, "E0128: generic parameter defaults cannot reference parameters before they are declared"),
        (9, 30, "E0770: the type of const parameters must not depend on other generic parameters"),
        (10, 47, op), (11, 30, "error: generic parameters may not be used in enum discriminant values"),
        (13, 46, "E0747: unresolved item provided when a constant was expected"), (13, 46, op),
    ].iter().map(|&(l, c, m)| (l, c, m.to_string())).collect();
    assert_eq!(errors, expected, "{stderr}");
    std::fs::remove_dir_all(&dir).unwrap();
}

const APP_CHILD: &str = "RELAX_CHECK_APP_CHILD";
/// `app_check_child` checks every workspace crate.
const APP_WORKSPACE: &str = "RELAX_CHECK_APP_WORKSPACE";
/// `app_check_child` checks only the root crate (`--root-only`).
const APP_ROOT_ONLY: &str = "RELAX_CHECK_APP_ROOT_ONLY";
const TARGET_CHILD: &str = "RELAX_CHECK_TARGET_CHILD";

/// In a child (APP_CHILD names the workspace folder): `makepad check app_pkg` there, as the command
/// line runs it (verbose: the type counts of the image it records and restores): the checked crates
/// load again, the crates below them come from the collected image.
#[test]
fn app_check_child() {
    let Some(dir) = std::env::var_os(APP_CHILD).map(std::path::PathBuf::from) else { return };
    let sysroot = std::env::var_os("RELAX_CHECK_REUSE_TEST_STD")
        .unwrap_or_else(|| concat!(env!("CARGO_MANIFEST_DIR"), "/std").into());
    std::env::set_var("RELAX_STD", sysroot);
    std::env::set_current_dir(&dir).unwrap();
    let sess = std::sync::Arc::new(crate::Session::default());
    let mut args = vec!["--verbose".to_string(), "--check".to_string()];
    if std::env::var_os(APP_WORKSPACE).is_some() { args.push("--workspace".to_string()); }
    if std::env::var_os(APP_ROOT_ONLY).is_some() { args.push("--root-only".to_string()); }
    args.push("app_pkg".to_string());
    let code = crate::run::cmd_run(&sess, &args);
    eprintln!("app child exit {code}");
}

#[test]
fn target_check_child() {
    let Some(dir) = std::env::var_os(TARGET_CHILD) else { return };
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    std::env::set_current_dir(dir).unwrap();
    let sess = crate::session_from_env(&[]).expect("session_from_env");
    let code = crate::run::cmd_run(&sess, &["--verbose".to_string(), "--check".to_string(), "app_pkg".to_string()]);
    eprintln!("target child exit {code}");
}

/// A wasm32 check beside a host check in one cache keeps its own 32-bit collected image: the first
/// wasm32 check does not restore the host's image, a wasm32 check after an edit restores its own with
/// 4-byte pointers, and a 64-bit transmute checked from it is still E0512. One workspace and cache
/// for the four checks; each assertion names its step. Where the web target's linear memory can
/// be reserved only (`web::activate`, macOS and Linux): a wasm32 check elsewhere stops at it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn wasm32_checks_restore_their_32bit_image_beside_a_host_check() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some()
        || std::env::var_os(APP_CHILD).is_some() || std::env::var_os(TARGET_CHILD).is_some() { return; }

    struct Workspace(std::path::PathBuf);
    impl Drop for Workspace {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }
    let workspace = Workspace(package("width-wasm32", &[]));
    let dir = &workspace.0;
    // Keep dep outside the app workspace: its array length must come from the retained prefix.
    for (folder, package, deps) in [("dep", "dep", ""), ("app", "app_pkg", "[workspace]\nresolver = \"2\"\n[dependencies]\ndep = { path = \"../dep\" }\n")] {
        std::fs::create_dir(dir.join(folder)).unwrap();
        std::fs::write(dir.join(folder).join("Cargo.toml"), format!(
            "[package]\nname = \"{package}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n{deps}"
        )).unwrap();
    }
    std::fs::write(dir.join("dep/lib.rs"), r#"pub struct Buf { pub bytes: [u8; 16] }
impl Drop for Buf { fn drop(&mut self) {} }
#[repr(isize)]
pub enum Tag { A = 1, B = 2 }
pub fn mk() -> Buf { Buf { bytes: [0; 16] } }
"#).unwrap();
    let app = r#"#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<usize>() == 4);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<&[u8]>() == 8);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<usize>() == 8);
#[cfg(target_pointer_width = "32")]
pub fn ptr_bits(x: usize) -> u32 { unsafe { core::mem::transmute(x) } }
pub fn touch() -> isize {
    let _b = dep::mk();
    dep::Tag::B as isize
}
"#;
    let source = dir.join("app/lib.rs");
    std::fs::write(&source, app).unwrap();
    let check = |step: &str, target: Option<&str>, expect_restore: bool, expect_error: Option<&str>| {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "check_reuse_tests::target_check_child", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(TARGET_CHILD, dir.join("app")).env("RELAX_CACHE_DIR", dir.join("cache")).env("RELAX_BOOT_TRACE", "1")
            .env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_WORKSPACE").env_remove("RELAX_CACHE");
        if let Some(target) = target { cmd.env("RELAX_CHECK_TARGET", target); } else { cmd.env_remove("RELAX_CHECK_TARGET"); }
        let out = crate::test_child::output(&mut cmd);
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && stdout.contains("1 passed"), "{step}: the check child failed\n{stdout}\n{stderr}");
        let code = stderr.lines().find_map(|l| l.strip_prefix("target child exit ")).and_then(|s| s.parse::<i32>().ok());
        let restored = stderr.lines().any(|l| l.starts_with("relax collected: restored at"));
        assert_eq!(restored, expect_restore, "{step}: collected restore for {target:?}: {stderr}");
        if expect_restore {
            assert!(stderr.lines().any(|l| l.starts_with("relax collected: prefix ") && l.contains("ends at app_pkg (")),
                "{step}: expected to retain dep and reload app_pkg: {stderr}");
        }
        assert!(!stderr.contains("panicked at") && !stderr.contains("internal:"), "{step}: a panic or internal error: {stderr}");
        if let Some(error) = expect_error {
            assert!(code.is_some_and(|c| c != 0) && stderr.contains(error), "{step}: expected {error}: {stderr}");
        } else {
            assert!(code == Some(0) && !stderr.contains(": E0") && !stderr.contains(": error:"), "{step}: expected a clean check: {stderr}");
        }
    };
    let wasm32 = Some("wasm32-unknown-unknown");
    check("the host check", None, false, None);
    check("the first wasm32 check (the host's image is not its own)", wasm32, false, None);
    let edited = format!("{app}pub fn probe() -> u32 {{ 1 }}\n");
    std::fs::write(&source, &edited).unwrap();
    check("the wasm32 check after an edit, from its 32-bit image", wasm32, true, None);
    std::fs::write(&source, edited.replace("ptr_bits(x: usize) -> u32", "ptr_bits(x: usize) -> u64")).unwrap();
    check("the wasm32 check of a 64-bit transmute, from its image", wasm32, true, Some("E0512"));
}

/// The collected image certifies each crate it holds by its fingerprint: an app check restores the
/// crates below its checked ones after every edit of those (a check that restored them writes its
/// graph, not the image again), and no crate that changed since loads from it -- an edited
/// dependency, or one whose features changed (another graph): the verdicts are the sources'. The
/// image is the program before its bodies were checked: it holds none of the types they made.
#[test]
fn an_app_check_restores_the_crates_its_image_holds_as_they_are() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some() || std::env::var_os(APP_CHILD).is_some() || std::env::var_os(TARGET_CHILD).is_some() { return; }
    let dir = package("appimage", &[("Cargo.toml", "[workspace]\nmembers = [\"dep\", \"app\"]\nresolver = \"2\"\n")]);
    let write = |f: &str, src: &str| {
        let path = dir.join(f);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, src).unwrap();
    };
    let dep = |ty: &str| format!("pub fn value() -> {ty} {{ 7 }}\n#[cfg(feature = \"extra\")]\npub fn extra() -> u32 {{ 1 }}\n");
    let app_toml = |features: &str| format!("[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\ndep = {{ path = \"../dep\"{features} }}\n");
    // the nested tuple is a type only the body's check makes
    let app = |unused: &str, body: &str| format!("pub fn top() -> u32 {{ let t: (u8, (u16, (u32, (u64, i8)))) = (1, (2, (3, (4, 5)))); {body} + t.1.1.0 }}\nfn {unused}() {{}}\n");
    write("dep/Cargo.toml", "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[features]\nextra = []\n");
    write("dep/lib.rs", &dep("u32"));
    write("app/Cargo.toml", &app_toml(""));
    write("app/lib.rs", &app("unused_a", "dep::value() + 1"));
    // (exit code, diagnostic lines, restored from the collected image, stderr)
    let check = || {
        let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "check_reuse_tests::app_check_child", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(APP_CHILD, &dir).env("RELAX_CACHE_DIR", dir.join("cache")).env("RELAX_BOOT_TRACE", "1")
            .env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_WORKSPACE").env_remove("RELAX_CACHE"));
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
        let code = stderr.lines().find_map(|l| l.strip_prefix("app child exit ")).map(|c| c.parse::<i32>().unwrap());
        let diags: Vec<String> = stderr.lines().filter(|l| l.contains(": warning: ") || l.contains(": error") || l.contains(": E0")).map(str::to_string).collect();
        let restored = stderr.lines().any(|l| l.starts_with("relax collected: restored at"));
        (code, diags, restored, stderr.into_owned())
    };
    let named = |diags: &[String], name: &str| diags.iter().any(|d| d.contains(name));
    // the number before `before` in the stderr line that starts with `prefix` and holds `before`
    let count = |stderr: &str, prefix: &str, before: &str| -> usize {
        let line = stderr.lines().find(|l| l.starts_with(prefix) && l.contains(before)).unwrap_or_else(|| panic!("no `{prefix}` line: {stderr}"));
        let head = &line[..line.rfind(before).unwrap()];
        head[head.rfind(|c: char| !c.is_ascii_digit()).unwrap() + 1..].parse().unwrap()
    };
    let cold = check();
    assert!(cold.0 == Some(0) && named(&cold.1, "unused_a") && !cold.2, "{}", cold.3);
    // the cold check snapshots the program before its bodies and records that as the image
    let boot = count(&cold.3, "relax check: boot snapshot of ", " types");
    let checked = count(&cold.3, "relax check: collected program recorded (true)", " types");
    assert!(boot < checked, "the bodies made types ({boot} before, {checked} after): {}", cold.3);
    // two edits of the checked crate: both checks restore the crates below it from the image the
    // cold check recorded, the second after the first wrote its graph
    for (before, now) in [("unused_a", "unused_b"), ("unused_b", "unused_c")] {
        write("app/lib.rs", &app(now, "dep::value() + 1"));
        let r = check();
        assert!(r.0 == Some(0) && r.2 && named(&r.1, now) && !named(&r.1, before), "the edit to {now}: {}", r.3);
        let held = count(&r.3, "relax collected: restored ", " types");
        assert!(held <= boot, "the image holds {held} types, the program before its bodies {boot}: {}", r.3);
    }
    // an edit of a kept crate: it loads from its source (the app's sum no longer adds up), and back
    write("dep/lib.rs", &dep("u64"));
    let r = check();
    assert!(r.0.is_some_and(|c| c != 0) && named(&r.1, "E0308"), "{}", r.3);
    write("dep/lib.rs", &dep("u32"));
    write("app/lib.rs", &app("unused_d", "dep::value() + 1"));
    let r = check();
    assert!(r.0 == Some(0) && named(&r.1, "unused_d") && !named(&r.1, "E0308"), "{}", r.3);
    // a feature of a kept crate turned on: another graph, nothing restores from the image
    write("app/Cargo.toml", &app_toml(", features = [\"extra\"]"));
    write("app/lib.rs", &app("unused_d", "dep::value() + dep::extra()"));
    let r = check();
    assert!(r.0 == Some(0) && !r.2 && named(&r.1, "unused_d") && !named(&r.1, "extra"), "{}", r.3);
    // and off again: the crate the image holds is the one without it
    write("app/Cargo.toml", &app_toml(""));
    let r = check();
    assert!(r.0.is_some_and(|c| c != 0) && r.2 && named(&r.1, "extra"), "{}", r.3);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// relax#39: an error in a crate the check does not check -- an unresolved import or a signature
/// error of a dependency outside the workspace -- fails the check, as cargo check fails compiling
/// that dependency: on the cold check, on the same check again (no run record, no collected image
/// of that load hides it) and after an edit of the checked crate; with the dependency fixed the
/// check passes. A published crate's error (its source under the cargo home's registry) also says
/// it is most likely a makepad run divergence and asks for a report; a path dependency's does not.
/// std, unchanged, is checked by the cold check alone: the next checks look its clean verdicts up.
#[test]
fn a_dependency_error_fails_the_check() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some() || std::env::var_os(APP_CHILD).is_some() || std::env::var_os(TARGET_CHILD).is_some() { return; }
    // a Windows path's drive colon is the path's: the error stays the dependency's on every host
    let windows = "C:\\ws\\dep\\lib.rs:1:19: E0425: cannot find type `NoSuchType` in this scope";
    assert_eq!(crate::check::place_of(windows), Some(("C:\\ws\\dep\\lib.rs", "1", "19", Some(" E0425: cannot find type `NoSuchType` in this scope"))));
    assert_eq!(crate::check::label_internal("C:\\ws\\lib.rs:2:3: oops\nmore"), "C:\\ws\\lib.rs:2:3: internal: oops\nmore");
    assert_eq!((crate::check::place_of("/ws/lib.rs:2:3"), crate::check::place_of("no place: here")), (Some(("/ws/lib.rs", "2", "3", None)), None));
    let dir = package("deperror", &[]);
    let write = |f: &str, src: &str| {
        let path = dir.join(f);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, src).unwrap();
    };
    write("ws/Cargo.toml", "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n");
    let app_toml = |dep: &str| format!("[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\ndep = {{ path = \"../../{dep}\" }}\n");
    write("ws/app/Cargo.toml", &app_toml("dep"));
    write("dep/Cargo.toml", "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n");
    let app = |n: u32| format!("pub fn top() -> u32 {{ dep::value() + {n} }}\n");
    // (exit code, stderr)
    let check = || {
        let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "check_reuse_tests::app_check_child", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(APP_CHILD, dir.join("ws")).env("RELAX_CACHE_DIR", dir.join("cache")).env("CARGO_HOME", dir.join("cargo"))
            .env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_WORKSPACE").env_remove("RELAX_CACHE"));
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
        let code = stderr.lines().find_map(|l| l.strip_prefix("app child exit ")).map(|c| c.parse::<i32>().unwrap());
        (code, stderr.into_owned())
    };
    // (`named`: the check names the crate whose error the load or check printed, as cargo does;
    // `published`: and asks for a report)
    let fails = |what: &str, code: &str, named: bool, published: bool| {
        let r = check();
        assert!(r.0.is_some_and(|c| c != 0) && r.1.contains(code) && (!named || r.1.contains("could not compile `dep`")), "{what}: {}", r.1);
        assert!(!r.1.contains(": internal:"), "{what}: a dependency's error is its own, not internal: {}", r.1);
        assert_eq!(r.1.contains("`dep` is a published crate"), published, "{what}: only a published crate's error asks for a report: {}", r.1);
        r.1
    };
    // the std bodies a check type-checked (its verbose line "std for the target: N crates, M body owners checked")
    let std_checked = |stderr: &str| stderr.lines().find_map(|l| l.split_once("std for the target: "))
        .and_then(|(_, r)| r.split(", ").nth(1)?.split(' ').next()?.parse::<usize>().ok());
    write("ws/app/lib.rs", &app(1));
    for (what, dep, code, named) in [
        ("an unresolved import", "use std::collections::NoSuchMap;\npub fn value() -> u32 { 7 }\n", "E0432", true),
        ("a field type", "pub struct S { pub f: NoSuchType }\npub fn value() -> u32 { 7 }\n", "E0425", true),
        // (a fn signature is collected when a body reaches it)
        ("a signature the app reaches", "pub fn value() -> NoSuchType { loop {} }\n", "E0425", true),
    ] {
        write("dep/lib.rs", dep);
        let cold = fails(&format!("{what}, cold"), code, named, false);
        let again = fails(&format!("{what}, again"), code, named, false);
        // (the first case's cold check is the test's first: its cache folder is new)
        if code == "E0432" {
            assert!(std_checked(&cold).is_some_and(|n| n > 0) && std_checked(&again) == Some(0), "std checked by the cold check alone: {:?} then {:?}", std_checked(&cold), std_checked(&again));
        }
        write("ws/app/lib.rs", &app(2));
        fails(&format!("{what}, after an app edit"), code, named, false);
        write("ws/app/lib.rs", &app(1));
    }
    // the same dependency as a published crate: its source under the cargo home's registry
    let registry_dep = "cargo/registry/src/index.example-0/dep-0.1.0";
    write(&format!("{registry_dep}/Cargo.toml"), "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n");
    write(&format!("{registry_dep}/lib.rs"), "pub fn value() -> NoSuchType { loop {} }\n");
    write("ws/app/Cargo.toml", &app_toml(registry_dep));
    fails("a published crate's signature the app reaches", "E0425", true, true);
    write("ws/app/Cargo.toml", &app_toml("dep"));
    write("dep/lib.rs", "pub fn value() -> u32 { 7 }\n");
    for what in ["fixed", "fixed, again"] {
        let r = check();
        assert!(r.0 == Some(0) && !r.1.contains("could not compile"), "{what}: {}", r.1);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An app check reads the crates below it through globs from their flattened export tables (rsim.rs
/// ExtTable): through a glob cycle (the root's `pub use inner::*` and inner's `use super::*`), an
/// enum's variants, and past a name two globs of the cycle give different items (that one is looked
/// up alone). Debug builds compare every answer of a table with the lookup of that one name (and
/// every proc macro name the reach filter skips with the walk for it); the verdicts are rustc's:
/// the names resolve, and a name the app's own two globs both provide is ambiguous where it is
/// used (E0659). A `pub(crate)` glob of the dependency's module brings the app nothing (relax
/// issue 186: its `Scalar` met the app's own through the app's two globs, E0659, and in a type
/// it named the dependency's `f32`, E0308). Nor does a private module's ambiguous name the
/// dependency's root globs beside a visible binding of it: the root's `Gear` is `tool`'s, and the
/// app's uses of it are clean, as rustc has them (a private module's two globs of `shader`
/// reached a framework crate's root through its `pub use vm::*`, and an app's single import of
/// a path through `shader` got the lint, which rustc does not report).
#[test]
fn an_app_check_reads_the_globs_of_unchecked_crates_as_rustc_does() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some() || std::env::var_os(APP_CHILD).is_some() || std::env::var_os(TARGET_CHILD).is_some() { return; }
    // (the dependency lives outside the workspace: an app check does not check it)
    let dir = package("appglobs", &[]);
    let write = |f: &str, src: &str| {
        let path = dir.join(f);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, src).unwrap();
    };
    write("ws/Cargo.toml", "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n");
    write("dep/Cargo.toml", "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n");
    write("dep/lib.rs", "pub mod inner;\nmod a { pub struct Dup; }\npub use inner::*;\npub use a::*;\npub enum Shape { Round, Square }\npub use Shape::*;\npub struct Thing;\npub fn root_fn() -> u32 { 1 }\nmod units { pub type Scalar = f32; }\npub mod prelude { pub struct Body; #[allow(unused_imports)] pub(crate) use crate::units::*; }\npub mod tool { pub struct Gear; }\nmod other { pub struct Gear; }\nmod mix { #[allow(unused_imports)] use super::tool::*; #[allow(unused_imports)] use super::other::*; pub fn mixed() -> u32 { 2 } }\npub use mix::*;\npub use tool::*;\n");
    write("dep/inner.rs", "use super::*;\nmod b { pub struct Dup; }\npub use b::*;\npub struct Inner;\npub fn inner_fn() -> u32 { root_fn() + 1 }\n");
    write("ws/app/Cargo.toml", "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\ndep = { path = \"../../dep\" }\n");
    let app = |clash: &str| format!("use dep::*;\npub fn top(s: Shape) -> u32 {{ let _ = Inner; root_fn() + inner_fn() + match s {{ Round => 1, Square => 2 }} }}\nuse dep::prelude::*;\nmod clock {{ pub struct Scalar; }}\nuse clock::*;\npub fn body() -> Body {{ let _s: Scalar = Scalar; Body }}\npub fn gear() -> u32 {{ let _ = Gear; let _ = dep::Gear; mixed() }}\npub mod two {{ use dep::Gear; pub fn h() {{ let _ = Gear; }} }}\n{clash}");
    let check = || {
        let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "check_reuse_tests::app_check_child", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(APP_CHILD, dir.join("ws")).env("RELAX_CACHE_DIR", dir.join("cache"))
            .env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_WORKSPACE").env_remove("RELAX_CACHE"));
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
        let code = stderr.lines().find_map(|l| l.strip_prefix("app child exit ")).map(|c| c.parse::<i32>().unwrap());
        (code, stderr.into_owned())
    };
    // the dep's names through the cycle and the enum glob, the app's `Scalar` beside the dep's
    // `pub(crate)` glob, and `Gear` past the private module's ambiguous one: no diagnostic
    write("ws/app/lib.rs", &app(""));
    let clean = check();
    assert!(clean.0 == Some(0) && !clean.1.contains(": error") && !clean.1.contains(": warning:"), "{}", clean.1);
    // `Thing`: the dep's (its table) and the app's own module's, both through a glob
    write("ws/app/lib.rs", &app("mod own { pub struct Thing; }\nuse own::*;\npub fn clash() -> u32 { let _ = Thing; 0 }\n"));
    let clash = check();
    assert!(clash.0.is_some_and(|c| c != 0) && clash.1.contains("E0659") && clash.1.contains("`Thing` is ambiguous"), "{}", clash.1);
    // the dep's own ambiguous `Dup` (its two globs): rustc reads it from metadata as an ambiguous
    // child, and each use -- through the glob, as a type, by path, by a single import and through
    // that import -- is the deny-by-default lint `ambiguous_glob_imports`, not E0659
    write("ws/app/lib.rs", &app("pub fn dup(_d: Dup) { let _ = Dup; let _ = dep::Dup; }\nmod one { use dep::Dup; pub fn g() { let _ = Dup; } }\n"));
    let dup = check();
    let lines: Vec<&str> = dup.1.lines().filter(|l| l.contains("`Dup` is ambiguous")).collect();
    assert!(dup.0.is_some_and(|c| c != 0) && lines.len() == 5 && lines.iter().all(|l| l.contains("ambiguous_glob_imports") && !l.contains("E0659")), "{}", dup.1);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A workspace app and a dependency outside it, checked as `makepad check app_pkg` checks them
/// (`app_check_child`): the app check does not check the dependency, and one cache serves the
/// checks.
struct AppAndDep(std::path::PathBuf);

impl AppAndDep {
    fn new(name: &str, app: &str, dep: &str) -> AppAndDep {
        let this = AppAndDep(package(name, &[]));
        this.write("ws/Cargo.toml", "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n");
        this.write("ws/app/Cargo.toml", "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\ndep = { path = \"../../dep\" }\n");
        this.write("dep/Cargo.toml", "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n");
        this.write("ws/app/lib.rs", app);
        this.write("dep/lib.rs", dep);
        this
    }

    fn write(&self, file: &str, src: &str) {
        let path = self.0.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, src).unwrap();
    }

    /// (exit code, stderr)
    fn check(&self) -> (i32, String) { self.check_of(false) }

    /// `check`, of every workspace crate when `workspace` (`--workspace`).
    fn check_of(&self, workspace: bool) -> (i32, String) { self.child(workspace, false) }

    /// `check` in Verify mode: each stored body verdict that stands found as its body's check.
    fn verify(&self) -> (i32, String) { self.child(false, true) }

    fn child(&self, workspace: bool, verify: bool) -> (i32, String) {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        if workspace { command.env(APP_WORKSPACE, "1"); } else { command.env_remove(APP_WORKSPACE); }
        if verify { command.env("RELAX_CACHE", "verify"); } else { command.env_remove("RELAX_CACHE"); }
        let out = crate::test_child::output(command
            .args(["--exact", "check_reuse_tests::app_check_child", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(APP_CHILD, self.0.join("ws")).env("RELAX_CACHE_DIR", self.0.join("cache"))
            .env_remove(APP_ROOT_ONLY).env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_WORKSPACE").env_remove("RELAX_CHECK_EAGER"));
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
        let code = stderr.lines().find_map(|l| l.strip_prefix("app child exit ")).map(|c| c.parse().unwrap());
        (code.expect("the child's exit line"), stderr.into_owned())
    }
}

impl Drop for AppAndDep {
    fn drop(&mut self) {
        if !std::thread::panicking() { let _ = std::fs::remove_dir_all(&self.0); }
    }
}

#[test]
fn a_refused_cache_is_reported_without_verbose() {
    if let Some(dir) = std::env::var_os(APP_CHILD) {
        std::env::set_current_dir(dir).unwrap();
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let sess = std::sync::Arc::new(crate::Session::default());
        assert_eq!(crate::run::cmd_run(&sess, &["--check".into(), "app_pkg".into()]), 0);
        return;
    }
    let ws = AppAndDep::new("refused-cache", "pub fn app() {}", "pub fn dep() {}");
    // A file in place of the private directory exercises the same refusal on every host.
    ws.write("occupied", "keep");
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    let out = crate::test_child::output(cmd
        .args(["--exact", "check_reuse_tests::a_refused_cache_is_reported_without_verbose", "--nocapture"])
        .env(APP_CHILD, ws.0.join("ws")).env("RELAX_CACHE_DIR", ws.0.join("occupied"))
        .env_remove("RELAX_CACHE").env_remove("RELAX_VERBOSE").env_remove("RELAX_WORKSPACE")
        .env_remove("RELAX_THREAD_MAX").env_remove("RELAX_BUILD_SCRIPT"));
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{log}");
    assert_eq!(log.matches("relax cache: off").count(), 1, "{log}");
    assert!(log.contains("occupied") && log.contains("RELAX_CACHE_DIR"), "{log}");
    assert_eq!(std::fs::read_to_string(ws.0.join("occupied")).unwrap(), "keep");
}

#[test]
fn restricted_single_reexport_does_not_leak_across_crates_via_glob() {
    let dep = "mod inner { pub(crate) fn f() -> u32 { 1 } }
        pub mod m { pub(crate) use super::inner::f; }
        pub mod host { pub fn f() -> u32 { 2 } }";
    let app = "mod combined { pub use dep::m::*; pub use dep::host::*; }
        pub fn call() -> u32 {
            let mut selected = combined::f;
            let _ = selected();
            selected = dep::host::f;
            selected()
        }";
    let ws = AppAndDep::new("restricted-reexport", app, dep);
    // The local's inferred fn-item type admits only host::f, even though both f's return u32.
    let (code, stderr) = ws.check();
    assert_eq!(code, 0, "the public glob must supply host::f unambiguously: {stderr}");
}

#[test]
fn restricted_item_does_not_shadow_pub_glob_across_crates() {
    let dep = "pub mod m { pub(crate) fn g(_a: u32, _b: u32) {} }
        pub mod host { pub fn g() -> u32 { 7 } }";
    let app = "mod combined { pub use dep::m::*; pub use dep::host::*; }
        pub fn call() -> u32 { combined::g() }";
    let ws = AppAndDep::new("restricted-item", app, dep);
    let (code, stderr) = ws.check();
    assert_eq!(code, 0, "the zero-argument public g must be selected: {stderr}");
}

#[test]
fn restricted_single_reexport_remains_visible_within_same_crate() {
    let dep = "mod inner { pub(crate) fn h() -> u32 { 3 } }
        pub mod a { pub(crate) use super::inner::h; }
        mod b { use crate::a::*; pub fn call() -> u32 { h() } }
        pub fn call() -> u32 { b::call() }";
    let app = "pub mod outer {
            pub mod child { pub(super) use dep::call as parent_only; }
            mod sibling { use super::child::*; pub fn call() -> u32 { parent_only() } }
            pub fn call() -> u32 { child::parent_only() + sibling::call() }
        }";
    let ws = AppAndDep::new("restricted-scope", app, dep);
    let (code, stderr) = ws.check();
    assert_eq!(code, 0, "the crate sibling, parent and its other child can use their imports: {stderr}");

    ws.write("ws/app/lib.rs", &format!("{app}
        mod uncle {{ pub fn from_uncle() -> u32 {{ crate::outer::child::parent_only() }} }}
        pub fn from_another_crate() -> u32 {{ dep::a::h() }}"));
    let (code, stderr) = ws.check();
    assert_ne!(code, 0, "uses outside the restricting scopes must fail: {stderr}");
    for name in ["parent_only", "h"] {
        assert!(stderr.contains(&format!("E0603: function import `{name}` is private")), "{name} must be diagnosed as private: {stderr}");
    }
}

/// The checked crates whose verdicts a check reused.
fn unchanged_crates(stderr: &str) -> usize {
    stderr.lines().find_map(|l| l.strip_prefix("relax check: ")?.split_once(" crates unchanged since a passing check"))
        .map_or(0, |(n, _)| n.split(' ').next().unwrap().parse().unwrap())
}

/// The bodies a check replayed from stored verdicts.
fn replayed_bodies(stderr: &str) -> usize {
    stderr.lines().find_map(|l| l.strip_prefix("relax check: ")?.split_once(" bodies replayed from stored verdicts"))
        .map_or(0, |(n, _)| n.split(' ').next().unwrap().parse().unwrap())
}

/// A dependency the check does not check enters the keys of the crates above it by its interface:
/// an edit in a plain fn body of it replays their crate verdict, and beside an edit of their own
/// their other bodies'. An edit of what their checks can read -- a const fn's body, an exported
/// macro, a signature, the body behind an `impl Trait` return, a static's value -- checks them
/// again (beside an edit of their own: the bodies that read it), and the error each brings is
/// reported.
#[test]
fn an_unchecked_dependency_is_keyed_by_its_interface() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some() || std::env::var_os(APP_CHILD).is_some() || std::env::var_os(TARGET_CHILD).is_some() { return; }
    let dep = "pub fn value() -> u32 { 7 }\npub const fn len() -> usize { 3 }\n\
        #[macro_export]\nmacro_rules! pick { () => { 1u32 } }\npub fn sig() -> u32 { 1 }\n\
        pub fn shown() -> impl core::fmt::Debug { 1u32 }\n\
        pub static WIDTH: usize = 2;\npub const COPY: usize = WIDTH;\n";
    let app = |n: u32| format!("fn needs_send<T: Send>(_: T) {{}}\n\
        pub fn top() -> u32 {{ dep::value() + dep::pick!() + dep::sig() }}\n\
        pub fn array() -> usize {{ let a: [u8; dep::len()] = [0; 3]; a.len() }}\n\
        pub fn copy() -> usize {{ let a: [u8; dep::COPY] = [0; 2]; a.len() }}\n\
        pub fn send() {{ needs_send(dep::shown()) }}\n\
        pub fn edited() -> u32 {{ {n} }}\n");
    let ws = AppAndDep::new("unchecked-iface", &app(1), dep);
    let cold = ws.check();
    assert_eq!((cold.0, unchanged_crates(&cold.1)), (0, 0), "cold: {}", cold.1);
    // a plain body of the dependency: the app's verdict stands
    let body = dep.replace("pub fn value() -> u32 { 7 }", "pub fn value() -> u32 {\n    let v = 8;\n    v\n}");
    ws.write("dep/lib.rs", &body);
    let r = ws.check();
    assert_eq!((r.0, unchanged_crates(&r.1)), (0, 1), "a body edit in the dependency: {}", r.1);
    // beside an edit of the app's: its other bodies' verdicts stand
    ws.write("dep/lib.rs", &body.replace("let v = 8;", "let v = 9;"));
    ws.write("ws/app/lib.rs", &app(2));
    let r = ws.check();
    assert_eq!((r.0, unchanged_crates(&r.1)), (0, 0), "a body edit in both: {}", r.1);
    assert!(replayed_bodies(&r.1) >= 4, "a body edit in both replays the app's other bodies: {}", r.1);
    for (what, old, new, code) in [
        ("a const fn's body", "pub const fn len() -> usize { 3 }", "pub const fn len() -> usize { 4 }", "E0308"),
        ("an exported macro", "() => { 1u32 }", "() => { 1u64 }", "E0308"),
        ("a signature", "pub fn sig() -> u32 { 1 }", "pub fn sig() -> u64 { 1 }", "E0308"),
        ("the body behind an impl Trait return", "-> impl core::fmt::Debug { 1u32 }", "-> impl core::fmt::Debug { std::marker::PhantomData::<*const u8> }", "E0277"),
        ("a static a constant reads", "pub static WIDTH: usize = 2;", "pub static WIDTH: usize = 5;", "E0308"),
    ] {
        assert!(dep.contains(old), "{what}");
        ws.write("dep/lib.rs", &dep.replace(old, new));
        let r = ws.check();
        assert!(r.0 != 0 && r.1.contains(code) && unchanged_crates(&r.1) == 0, "{what}: the app is checked again and {code} reported: {}", r.1);
        // (with an edit of the app's too: of the body verdicts of the old interface, those of the
        // bodies that name nothing it changed stand -- red/green -- each as its body's check)
        ws.write("ws/app/lib.rs", &app(3));
        let v = ws.verify();
        assert!(v.1.contains(" stored body verdicts verified, 0 differ"), "{what}, with an app edit: a verdict that stands differs from its body's check: {}", v.1);
        let r = ws.check();
        assert!(r.0 != 0 && r.1.contains(code), "{what}, with an app edit: {}", r.1);
        ws.write("ws/app/lib.rs", &app(2));
        ws.write("dep/lib.rs", dep);
        let r = ws.check();
        assert_eq!(r.0, 0, "{what} undone: {}", r.1);
    }
}

/// A workspace check releases each crate's checked bodies as the crate finishes and asks for none
/// of them again, though the crate above reads the one below: its generic and const fns, the
/// hidden types behind its `impl Trait` and `async fn` returns, array lengths in its bodies. The
/// diagnostics are those a check holding every body reports: the lint of the crate below, and an
/// error only the crate below's types show.
#[test]
fn a_workspace_check_releases_finished_crates_bodies() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some() || std::env::var_os(APP_CHILD).is_some() || std::env::var_os(TARGET_CHILD).is_some() { return; }
    let dep = "pub const fn width() -> usize { 3 }\n\
        pub fn twice<T: Copy>(t: T) -> [T; 2] { [t; 2] }\n\
        pub fn shown() -> impl core::fmt::Debug + Send { 1u32 }\n\
        pub fn plain(x: usize) -> usize { x + 1 }\n\
        pub async fn later(x: u32) -> u32 { x + 1 }\n\
        pub fn sized() -> usize { let a: [u8; width() + 1] = [0; 4]; let unused = 1; a.len() }\n\
        pub trait Items { fn items(&self) -> impl Iterator<Item = usize>; }\n\
        pub struct S;\n\
        impl Items for S { fn items(&self) -> impl Iterator<Item = usize> { core::iter::empty() } }\n";
    let app = |tail: &str| format!("fn needs_send<T: Send>(_: T) {{}}\n\
        pub fn top() -> usize {{ let a: [u8; dep::width()] = [0; 3]; needs_send(dep::shown()); needs_send(dep::later(1)); \
        dep::plain(dep::twice(a.len()).len()) + dep::sized() + dep::Items::items(&dep::S).count() }}\n{tail}");
    let ws = AppAndDep::new("release", &app(""), dep);
    // the dependency a member of the workspace, beside the app
    ws.write("ws/Cargo.toml", "[workspace]\nmembers = [\"app\", \"dep\"]\nresolver = \"2\"\n");
    ws.write("ws/app/Cargo.toml", "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\ndep = { path = \"../dep\" }\n");
    ws.write("ws/dep/Cargo.toml", "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n");
    ws.write("ws/dep/lib.rs", dep);
    // (released, checked again)
    let released = |stderr: &str| {
        let line = stderr.lines().find_map(|l| l.strip_prefix("relax check: released ")?.split_once(" checked bodies as their crates finished, "))
            .unwrap_or_else(|| panic!("no release line: {stderr}"));
        (line.0.parse::<usize>().unwrap(), line.1.split(' ').next().unwrap().parse::<usize>().unwrap())
    };
    let clean = ws.check_of(true);
    assert_eq!(clean.0, 0, "{}", clean.1);
    assert!(clean.1.contains("2 crates type- and borrow-checked"), "both crates are checked: {}", clean.1);
    let (gone, again) = released(&clean.1);
    // each crate's one fn that nothing reads again (`dep::plain`, `needs_send`): the others are
    // const, define a hidden type or own an array length
    assert_eq!((gone, again), (2, 0), "released {gone}, checked again {again}: {}", clean.1);
    assert!(clean.1.contains("unused variable: `unused`"), "the dependency's lint: {}", clean.1);
    ws.write("ws/app/lib.rs", &app("pub fn wrong() -> u32 { dep::twice(1u8)[0] }\n"));
    let wrong = ws.check_of(true);
    assert!(wrong.0 != 0 && wrong.1.contains("E0308"), "{}", wrong.1);
    assert_eq!(released(&wrong.1).1, 0, "{}", wrong.1);
}

/// A check keeps the earlier checks' verdicts when its dependencies are many: each has an
/// interface table in the store, and an edit undone finds the verdict of before it.
#[test]
fn many_unchecked_dependencies_keep_the_earlier_verdicts() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some() || std::env::var_os(APP_CHILD).is_some() || std::env::var_os(TARGET_CHILD).is_some() { return; }
    const MORE: usize = 90;
    let app = |n: u32| format!("pub fn edited() -> u32 {{ dep::value() + {n} }}\n");
    let ws = AppAndDep::new("many-deps", &app(1), "pub fn value() -> u32 { 7 }\n");
    let mut deps = String::new();
    for i in 0..MORE {
        ws.write(&format!("more{i}/Cargo.toml"), &format!("[package]\nname = \"more{i}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n"));
        ws.write(&format!("more{i}/lib.rs"), "pub fn f() {}\n");
        deps.push_str(&format!("more{i} = {{ path = \"../../more{i}\" }}\n"));
    }
    ws.write("ws/app/Cargo.toml", &format!("[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\ndep = {{ path = \"../../dep\" }}\n{deps}"));
    let cold = ws.check();
    assert_eq!((cold.0, unchanged_crates(&cold.1)), (0, 0), "cold: {}", cold.1);
    for n in [2, 3] {
        ws.write("ws/app/lib.rs", &app(n));
        let r = ws.check();
        assert_eq!((r.0, unchanged_crates(&r.1)), (0, 0), "edit {n}: {}", r.1);
    }
    ws.write("ws/app/lib.rs", &app(1));
    let r = ws.check();
    assert_eq!((r.0, unchanged_crates(&r.1)), (0, 1), "the first edit undone finds the first check's verdict: {}", r.1);
}

/// A trait method with no body that returns `impl Trait` leaves the check's bodies storable: an
/// edit of one body replays the others'. (Checking such a method once reported an error no
/// diagnostic showed, and the check then stored no body verdict at all.)
#[test]
fn a_required_trait_method_with_impl_trait_keeps_body_verdicts() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some() || std::env::var_os(APP_CHILD).is_some() || std::env::var_os(TARGET_CHILD).is_some() { return; }
    let app = |n: u32| format!("pub trait Items {{\n    fn items(&self) -> impl Iterator<Item = usize>;\n    async fn later(&self) -> usize;\n}}\n\
        pub struct S;\n\
        impl Items for S {{\n    fn items(&self) -> impl Iterator<Item = usize> {{ core::iter::empty() }}\n    async fn later(&self) -> usize {{ 1 }}\n}}\n\
        pub fn total() -> usize {{ S.items().count() }}\npub fn kept() -> u32 {{ dep::value() }}\npub fn edited() -> u32 {{ {n} }}\n");
    let ws = AppAndDep::new("rpitit", &app(1), "pub fn value() -> u32 { 7 }\n");
    let cold = ws.check();
    assert_eq!(cold.0, 0, "{}", cold.1);
    assert!(!cold.1.contains("body verdicts not stored"), "{}", cold.1);
    ws.write("ws/app/lib.rs", &app(2));
    let edit = ws.check();
    assert_eq!(edit.0, 0, "{}", edit.1);
    assert!(replayed_bodies(&edit.1) >= 2, "the other bodies replay: {}", edit.1);
    // an impl method that returns another type is still refused
    ws.write("ws/app/lib.rs", &app(2).replace("core::iter::empty()", "core::iter::empty::<u8>()"));
    let wrong = ws.check();
    assert!(wrong.0 != 0 && wrong.1.contains("E0271"), "{}", wrong.1);
}

/// The first check of a program with a `#[global_allocator]` stores std's verdicts and its
/// collected image under the keys the next check looks them up by: the check after an edit checks
/// no std body and restores the crates below the edited one, though a module of the edited crate
/// that nothing names was loaded with the others.
#[test]
fn a_first_check_persists_std_and_the_collected_program() {
    if std::env::var_os(CHILD).is_some() || std::env::var_os(EARLY_CHILD).is_some() || std::env::var_os(APP_CHILD).is_some() || std::env::var_os(TARGET_CHILD).is_some() { return; }
    let app = |n: u32| format!("use std::alloc::{{GlobalAlloc, Layout, System}};\nmod idle;\n\
        struct Counting;\n\
        unsafe impl GlobalAlloc for Counting {{\n\
            unsafe fn alloc(&self, l: Layout) -> *mut u8 {{ unsafe {{ System.alloc(l) }} }}\n\
            unsafe fn dealloc(&self, p: *mut u8, l: Layout) {{ unsafe {{ System.dealloc(p, l) }} }}\n\
        }}\n\
        #[global_allocator]\nstatic ALLOCATOR: Counting = Counting;\n\
        pub fn edited() -> u32 {{ dep::value() + {n} }}\n");
    let ws = AppAndDep::new("first-persists", &app(1), "pub fn value() -> u32 { 7 }\n");
    ws.write("ws/app/idle.rs", "#[allow(dead_code)]\nfn nothing_names_this() -> u32 { 1 }\n");
    // the std bodies a check type-checked
    let std_checked = |stderr: &str| stderr.lines().find_map(|l| l.split_once("std for the target: "))
        .and_then(|(_, r)| r.split(", ").nth(1)?.split(' ').next()?.parse::<usize>().ok());
    let cold = ws.check();
    assert!(cold.0 == 0 && std_checked(&cold.1).is_some_and(|n| n > 0), "cold: {}", cold.1);
    assert!(cold.1.contains("relax check: collected program recorded (true)"), "the cold check records the program: {}", cold.1);
    ws.write("ws/app/lib.rs", &app(2));
    let edit = ws.check();
    assert_eq!((edit.0, std_checked(&edit.1)), (0, Some(0)), "the first edit checks no std body: {}", edit.1);
    assert!(edit.1.contains("relax collected: restored "), "the first edit restores the program: {}", edit.1);
}

/// The passes a crate's check splits over the pool -- the unused imports' block scopes and
/// macro names, dead code's reachability -- report what one thread reports, each report once:
/// a crate of several slices of each, checked with one job and with eight.
#[test]
fn the_pooled_passes_of_one_crate_report_what_one_thread_reports() {
    if std::env::var_os(CHILD).is_some() { return; }
    // dead items, an unused import in the root and in every third body, a used one in the others
    let mut lib = String::from("use std::fmt::Debug;\nmod used { pub fn one() -> u32 { 1 } pub fn two() -> u32 { 2 } }\npub struct Held;\n");
    for i in 0..48 {
        let body = if i % 3 == 0 { "use crate::used::two; 0" } else { "use crate::used::one; one()" };
        lib.push_str(&format!("pub fn call{i}() -> u32 {{ {body} }}\nfn dead{i}() {{}}\n"));
    }
    let bin = "fn main() { let _ = pkg::call0(); }\n";
    let dir = package("pooled", &[("lib.rs", &lib), ("bin.rs", bin)]);
    let one = check_in_child(&dir, false, &[("RELAX_JOBS", "1")]);
    let many = check_in_child(&dir, false, &[("RELAX_JOBS", "8")]);
    assert_eq!((&one.diags, one.code), (&many.diags, many.code), "one job {one:?}, eight {many:?}");
    let count = |what: &str| many.diags.iter().filter(|d| d.contains(what)).count();
    assert_eq!((count("unused import"), count("is never used"), many.code), (17, 49, 0), "{many:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A library whose item checks and bodies each use imports of their own: `Debug` and `Display`
/// only signatures and impl headers name, `Held` only a struct a body defines, `Spare` nothing,
/// `Write` only an impl in the `const _` block that imports it; a dead fn, an unmet expectation,
/// array lengths in a field and a signature.
const ITEMS: &str = "#![allow(unused_mut)]
use std::fmt::{Debug, Display};
use crate::kit::Held;
use crate::kit::Spare;
pub mod kit { pub struct Held(pub u8); pub struct Spare; pub const LEN: usize = 3; }
pub struct Row { pub cells: [u8; kit::LEN] }
pub trait Show { fn show<T: Debug>(&self, t: T) -> [u8; 2]; }
impl Show for Row { fn show<T: Debug>(&self, _t: T) -> [u8; 2] { [self.cells[0], 0] } }
pub fn named<T: Display>(_t: &T) {}
fn dead() {}
#[expect(non_snake_case)]
pub fn met_nowhere() {}
pub fn local() -> u8 { struct Local(Held); let l = Local(Held(1)); (l.0).0 }
pub fn body() -> u32 { 1 }
const _: () = { use std::fmt::Write; pub struct Sink; impl Write for Sink { fn write_str(&mut self, _s: &str) -> std::fmt::Result { Ok(()) } } };
";
const ITEMS_BIN: &str = "fn main() { let _ = pkg::body() + pkg::local() as u32; }\n";

/// A body edit replays the library's item checks from their stored verdict: what they print is
/// what a check of every crate prints, the imports only signatures use stay used, an import only
/// a body's own item uses is reported once that item is gone, and Verify mode compares the stored
/// verdicts, the items' and the bodies', with the checks and finds them equal. With an import
/// report to make, the replayed checks run after all, so a stored verdict that lacked uses makes
/// no false report.
#[test]
fn a_body_edit_replays_the_item_checks() {
    if std::env::var_os(CHILD).is_some() { return; }
    let dir = package("items", &[("lib.rs", ITEMS), ("bin.rs", ITEMS_BIN)]);
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.items, first.code), (0, 0), "nothing stored yet: {first:?}");
    let has = |r: &Run, what: &str| r.diags.iter().filter(|d| d.contains(what)).count();
    assert_eq!((has(&first, "unused import"), has(&first, "is never used"), has(&first, "unfulfilled")), (1, 1, 1), "{first:?}");
    let edited = ITEMS.replace("pub fn body() -> u32 { 1 }", "pub fn body() -> u32 {\n    2\n}");
    std::fs::write(dir.join("lib.rs"), &edited).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &[], "a body edit");
    // (the unused import is a candidate: reported once the replayed checks ran after all)
    assert!(reused.hits == 1 && reused.items == 1 && reused.items_again > 0, "the library's item checks replayed: {reused:?}");
    assert_eq!((cold.items, cold.items_verified), (0, 2), "both crates' stored item verdicts compared: {cold:?}");
    assert_eq!(has(&reused, "unused import"), 1, "{reused:?}");
    // the struct the body defines goes, and with it the only use of `Held`
    let without = edited.replace("struct Local(Held); let l = Local(Held(1)); (l.0).0", "1");
    std::fs::write(dir.join("lib.rs"), &without).unwrap();
    let (reused, _) = reused_and_verified(&dir, &[], "a body's own item removed");
    assert_eq!(reused.items, 1, "{reused:?}");
    assert_eq!(has(&reused, "unused import"), 2, "the import only a body's item used is reported: {reused:?}");
    // a stored verdict that lacked its uses (a test hook) holds the import reports back: the item
    // checks run after all and the reports are a full check's
    std::fs::write(dir.join("lib.rs"), edited.replace("    2\n", "    3\n")).unwrap();
    let dropped = [("RELAX_CHECK_REUSE_DROP_ITEM_USES", "1")];
    let reused = check_in_child(&dir, true, &dropped);
    let full = check_in_child(&dir, false, &[]);
    assert!(reused.items == 1 && reused.items_again > 0, "{reused:?}");
    assert_eq!((&reused.diags, reused.code), (&full.diags, full.code), "after the item checks ran: {reused:?}, {full:?}");
    // with no import report to make, nothing replayed is checked after all
    let tidy = ITEMS.replace("use crate::kit::Spare;\n", "");
    std::fs::write(dir.join("lib.rs"), &tidy).unwrap();
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.items, first.code), (0, 0), "a `use` edit: {first:?}");
    std::fs::write(dir.join("lib.rs"), tidy.replace("pub fn body() -> u32 { 1 }", "pub fn body() -> u32 { 5 }")).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &[], "a body edit with no import report");
    // (verified: the library's; the binary, reused by the check before, has none stored under the
    // library's new interface)
    assert_eq!((reused.items, reused.rechecked, reused.items_again, cold.items_verified), (1, 0, 0, 1), "{reused:?}, {cold:?}");
    assert_eq!(has(&reused, "unused import"), 0, "the imports only signatures use stay used: {reused:?}");
    // Verify mode names such a verdict
    std::fs::write(dir.join("lib.rs"), edited.replace("    2\n", "    4\n")).unwrap();
    let again = check_in_child(&dir, true, &[]);
    assert_eq!(again.code, 0, "{again:?}");
    let verify = check_in_child(&dir, true, &[("RELAX_CACHE", "verify"), ("RELAX_CHECK_REUSE_DROP_ITEM_USES", "1")]);
    assert!(has(&verify, "a stored item verdict differs from the item checks") == 1, "{verify:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A body edit leaves the constants and statics whose text it did not change as a passing check
/// evaluated them, one another fn's body holds among them: they are not evaluated again. One the
/// edited body holds is; an edit of a `const fn` (interface) evaluates them all; and an
/// evaluation that said something (an expectation it met) is no part of a stored verdict, so it
/// is said again.
#[test]
fn a_body_edit_leaves_unchanged_constants_and_statics_as_evaluated() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = "pub mod vals { pub const fn two() -> u32 { 2 } }
pub mod hit {
    use crate::vals::two;
    pub const N: u32 = 10 / two();
    pub static S: u32 = N + two();
}
pub fn local() -> u32 { const KEPT: u32 = hit::N; KEPT }
pub fn body() -> u32 { 1 }
pub fn holds() -> u32 { hit::S + hit::N }
const _: () = { const DEEP: u32 = hit::N + 1; let _ = DEEP; };
";
    let dir = package("standing", &[("lib.rs", lib), ("bin.rs", "fn main() { pkg::body(); pkg::holds(); pkg::local(); }\n")]);
    let write = |text: &str| std::fs::write(dir.join("lib.rs"), text).unwrap();
    let alike = |what: &str, env: &[(&str, &str)]| {
        let reused = check_in_child(&dir, true, env);
        let full = check_in_child(&dir, false, env);
        assert_eq!((&reused.diags, reused.code), (&full.diags, full.code), "{what}: reused {reused:?}, full {full:?}");
        reused
    };
    let first = check_in_child(&dir, true, &[]);
    assert_eq!((first.code, first.stood), (0, 0), "{first:?}");
    write(&lib.replace("{ 1 }", "{ 3 }"));
    let reused = alike("a body edit", &[]);
    assert_eq!((reused.items, reused.stood), (1, 5), "`N`, `S`, the `const _`, the constant in its block and the one `local` holds stand: {reused:?}");
    let verify = check_in_child(&dir, true, &[("RELAX_CACHE", "verify")]);
    assert!(verify.code == 0 && verify.stood == 0 && verify.diags.is_empty(), "Verify mode evaluates all: {verify:?}");
    // a static the edited body holds is the body's text: evaluated
    write(&lib.replace("{ 1 }", "{ static L: u32 = 1 / 0; L }"));
    let reused = alike("a body's own static", &[]);
    assert!(reused.items == 1 && reused.stood == 5 && reused.diags.iter().any(|d| d.contains("E0080")), "{reused:?}");
    // the const fn both values rest on: the interface changed
    write(&lib.replace("{ 2 }", "{ 0 }"));
    let reused = alike("a const fn edit", &[]);
    assert!(reused.stood == 0 && reused.diags.iter().any(|d| d.contains("E0080")), "{reused:?}");
    // an evaluation that met an expectation: said again by every check, never stood on
    let long = "#[expect(long_running_const_eval)]
pub const LONG: u32 = { let mut i = 0; while i < 1000 { i += 1; } i };
pub fn body() -> u32 { 1 }
";
    let tiny = [("RELAX_CHECK_REUSE_TINY_CONST_LIMIT", "1")];
    write(long);
    std::fs::write(dir.join("bin.rs"), "fn main() { pkg::body(); let _ = pkg::LONG; }\n").unwrap();
    let first = alike("a long evaluation", &tiny);
    assert_eq!(first.code, 0, "{first:?}");
    write(&long.replace("{ 1 }", "{ 3 }"));
    let reused = alike("a body edit beside a long evaluation", &tiny);
    assert_eq!((reused.items, reused.stood), (0, 0), "no item verdict was stored: {reused:?}");
    // the same one in a fn's body, written by an edit beside stored item verdicts: that body's
    // verdict is not stored either, so a later edit elsewhere says it again
    let quiet = "pub fn longer() -> u32 { 1 }
pub fn body() -> u32 { 1 }
";
    let held = quiet.replace("pub fn longer() -> u32 { 1 }", "pub fn longer() -> u32 {
    #[expect(long_running_const_eval)]
    const LONG: u32 = { let mut i = 0; while i < 1000 { i += 1; } i };
    LONG
}");
    std::fs::write(dir.join("bin.rs"), "fn main() { pkg::body(); pkg::longer(); }\n").unwrap();
    write(quiet);
    assert_eq!(check_in_child(&dir, true, &tiny).code, 0);
    write(&held);
    let first = alike("a body gains a long evaluation", &tiny);
    assert_eq!(first.items, 1, "{first:?}");
    write(&held.replace("pub fn body() -> u32 { 1 }", "pub fn body() -> u32 { 3 }"));
    let reused = alike("a body edit beside a body with a long evaluation", &tiny);
    assert_eq!(reused.items, 1, "{reused:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Constants and statics are interpreted beside the body checks, each once its own check is
/// clean: what a check prints (an evaluation's errors, a type error's, an import only an
/// initializer uses) is the same on one thread and on many, and a body edit's stored verdicts
/// hold in Verify mode.
#[test]
fn constants_interpreted_beside_the_bodies_report_alike_on_any_thread_count() {
    if std::env::var_os(CHILD).is_some() { return; }
    let mut lib = String::from("pub mod kit { pub const fn half(x: u32) -> u32 { x / 2 } pub const ONE: u32 = 1; }\npub mod uses { use crate::kit::{half, ONE}; pub const TWO: u32 = half(4) * ONE; }\n");
    for i in 0..24 {
        lib.push_str(&format!("pub const SUM{i}: u32 = {{ let mut n = 0; let mut k = 0; while k < {i} {{ n += crate::kit::half(k); k += 1; }} n }};\npub static ROW{i}: [u32; 64] = [SUM{i}; 64];\npub fn row{i}() -> u32 {{ ROW{i}[0] + uses::TWO }}\n"));
    }
    let broken = format!("{lib}pub const ZERO: u32 = 1 / (kit::ONE - 1);\npub static OVER: u8 = 255u8 + kit::ONE as u8;\npub const READS: u32 = ZERO + 1;\npub const ILL: u32 = true;\npub const PAST: u32 = [1u32; 2][kit::ONE as usize + 1];\n");
    let bin = "fn main() { pkg::row0(); pkg::row23(); }\n";
    let dir = package("interpreted-beside", &[("lib.rs", &broken), ("bin.rs", bin)]);
    let one = check_in_child(&dir, false, &[("RELAX_JOBS", "1")]);
    for _ in 0..3 {
        let many = check_in_child(&dir, false, &[("RELAX_JOBS", "8")]);
        assert_eq!((&one.diags, one.code), (&many.diags, many.code), "one job, then eight");
    }
    assert!(one.code != 0 && one.diags.iter().filter(|d| d.contains("E0080")).count() >= 3 && one.diags.iter().any(|d| d.contains("E0308")), "{one:?}");
    // clean: the stored verdicts of a check on eight threads hold what one thread's records
    std::fs::write(dir.join("lib.rs"), &lib).unwrap();
    let first = check_in_child(&dir, true, &[("RELAX_JOBS", "8")]);
    assert_eq!(first.code, 0, "{first:?}");
    std::fs::write(dir.join("lib.rs"), lib.replace("ROW0[0] + uses::TWO", "ROW0[1] + uses::TWO")).unwrap();
    let verify = check_in_child(&dir, true, &[("RELAX_JOBS", "1"), ("RELAX_CACHE", "verify")]);
    assert!(verify.code == 0 && verify.verified > 0 && !verify.diags.iter().any(|d| d.contains("internal: ")), "{verify:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The feature gates run beside the dead code pass's reachability: an error of theirs still keeps
/// every late lint from being reported, and without one the dead code is.
#[test]
fn a_feature_gate_error_keeps_the_late_lints_back() {
    if std::env::var_os(CHILD).is_some() { return; }
    let lib = "fn dead() {}\npub fn live() -> u32 { 1 }\n";
    let dir = package("gates-beside", &[("lib.rs", lib), ("bin.rs", "fn main() { pkg::live(); }\n")]);
    let clean = check_in_child(&dir, false, &[]);
    assert!(clean.code == 0 && clean.diags.iter().any(|d| d.contains("never used")), "{clean:?}");
    std::fs::write(dir.join("lib.rs"), format!("{lib}pub auto trait Gated {{}}\n")).unwrap();
    let gated = check_in_child(&dir, false, &[]);
    assert!(gated.code != 0 && gated.diags.iter().any(|d| d.contains("E0658")), "{gated:?}");
    assert!(!gated.diags.iter().any(|d| d.contains("never used")), "{gated:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The import uses a name lookup records are its own, whichever lookups came before it: a body's
/// stored verdict holds what its lookups record, and which body asks first depends on the
/// threads. Constants: a value is evaluated once, by whichever body asks first -- `first` in the
/// check that stores (one job: owner order), `second` once the edit takes the question from
/// `first`, when Verify mode checks every body against its stored verdict.
#[test]
fn a_stored_body_verdict_holds_the_same_uses_whichever_body_asked_first() {
    if std::env::var_os(CHILD).is_some() { return; }
    // `Kind` is used only by `FACE`'s value
    let lib = "pub mod vals { #[repr(u8)] pub enum Kind { Face = 1 } }
pub mod hit {
    use crate::vals::Kind;
    pub const FACE: u8 = Kind::Face as u8;
}
pub fn first(x: u8) -> bool { matches!(x, hit::FACE) }
pub fn second(x: u8) -> bool { match x { hit::FACE => true, _ => false } }
";
    let dir = package("first-asker", &[("lib.rs", lib), ("bin.rs", "fn main() { pkg::first(0); pkg::second(0); }\n")]);
    let one = [("RELAX_JOBS", "1")];
    let first = check_in_child(&dir, true, &one);
    assert_eq!(first.code, 0, "{first:?}");
    let edited = lib.replace("{ matches!(x, hit::FACE) }", "{ x == 0 }");
    assert_ne!(edited, lib);
    std::fs::write(dir.join("lib.rs"), edited).unwrap();
    let verify = check_in_child(&dir, true, &[("RELAX_JOBS", "1"), ("RELAX_CACHE", "verify")]);
    assert!(verify.verified > 0 && verify.code == 0, "{verify:?}");
    let differing: Vec<&String> = verify.diags.iter().filter(|d| d.contains("internal: ")).collect();
    assert!(differing.is_empty(), "a stored verdict depends on which body asked first: {differing:#?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

const WALK_CHILD: &str = "RELAX_CHECK_WALK_CHILD";

/// In a child (the recording of import uses is the process's): a walk through globs that meets a
/// module twice (`r` -> `a` -> `c` and `r` -> `b` -> `c`) memoizes `b`'s answer with every use
/// `b`'s lookup goes through, those of `c`'s globs too, though the walk had read `c` already.
#[test]
fn a_glob_walk_memoizes_every_use_of_a_module_it_meets_twice() {
    if std::env::var_os(WALK_CHILD).is_none() {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "check_reuse_tests::a_glob_walk_memoizes_every_use_of_a_module_it_meets_twice", "--test-threads=1", "--format=terse"]).env(WALK_CHILD, "1");
        let out = crate::test_child::output(&mut cmd);
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        return;
    }
    let lib = "pub mod d { pub fn target() {} }
pub mod c { pub use super::d::*; }
pub mod a { pub(crate) use super::c::*; }
pub mod b { pub use super::c::*; }
pub mod r { pub use super::a::*; pub use super::b::*; }
";
    let dir = package("glob-walk", &[("lib.rs", lib)]);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let sess = std::sync::Arc::new(crate::Session::default());
    relax_front::program::set_record_import_uses(true);
    let mut prog = crate::program::Program::new(&sess);
    let (_, std_deps) = crate::load_std_crates(&sess, &mut prog).unwrap();
    let root = prog.load_crate_deferred("pkg", dir.join("lib.rs").to_str().unwrap(), 2021, crate::program_cfg(&sess, &[]), std_deps).unwrap();
    prog.resolve_imports();
    prog.body_memos.store(true, std::sync::atomic::Ordering::Relaxed);
    let module = |name: &str| prog.mods.iter().position(|m| m.krate == root && prog.def_path(m.def).ends_with(name)).unwrap() as u32;
    let target = prog.syms.intern_late("target");
    let globs = |name: &str| {
        let (found, uses) = relax_front::program::capture_import_uses(|| prog.lookup_in_module(module(name), target, false, &mut Vec::new()));
        assert!(found.is_some(), "{name}::target");
        let mut through: Vec<u32> = uses.glob.iter().map(|g| g.0).collect();
        through.sort_unstable();
        through.dedup();
        through
    };
    globs("::r");
    let b = globs("::b");
    assert!(b.contains(&module("::b")) && b.contains(&module("::c")), "`b::target` goes through `b`'s glob and `c`'s: {b:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An edit of what the item checks rest on -- a signature, a field, an impl header, a `use`, a
/// constant, an attribute, an item a macro writes, an impl or a macro a body holds -- checks the
/// items again, and the check prints what a check of every crate prints.
#[test]
fn an_item_edit_checks_the_items_again() {
    if std::env::var_os(CHILD).is_some() { return; }
    let base = format!("{ITEMS}macro_rules! made {{ ($t:ty) => {{ pub fn made() -> $t {{ 0 }} }} }}\nmade!(u8);\npub fn holds() -> u8 {{ 0 }}\n");
    let dir = package("item-edits", &[("lib.rs", &base), ("bin.rs", ITEMS_BIN)]);
    let first = check_in_child(&dir, true, &[]);
    assert_eq!(first.code, 0, "{first:?}");
    let mut text = base.clone();
    let edits: [(&str, &str, &str); 8] = [
        ("a signature", "pub fn named<T: Display>(_t: &T) {}", "pub fn named<T: Display>(_t: &T, _n: u8) {}"),
        ("a field", "pub struct Row { pub cells: [u8; kit::LEN] }", "pub struct Row { pub cells: [u8; kit::LEN], pub n: u8 }"),
        ("an impl header", "impl Show for Row {", "impl Show for Row where u8: Copy {"),
        ("a use", "use crate::kit::Spare;\n", ""),
        ("a constant", "pub const LEN: usize = 3;", "pub const LEN: usize = 4;"),
        ("an attribute", "#[expect(non_snake_case)]\n", ""),
        ("a macro's item", "made!(u8);", "made!(u16);"),
        ("an impl a body holds", "pub fn holds() -> u8 { 0 }", "pub fn holds() -> u8 { struct In; impl Show for In { fn show<T: std::fmt::Debug>(&self, _t: T) -> [u8; 2] { [0, 0] } } 0 }"),
    ];
    for (what, from, to) in edits {
        assert!(text.contains(from), "{what}");
        text = text.replace(from, to);
        std::fs::write(dir.join("lib.rs"), &text).unwrap();
        let (reused, cold) = reused_and_verified(&dir, &[], what);
        // (Verify mode then compares the verdict that check stored)
        assert!(reused.items == 0 && cold.items_verified >= 1, "{what}: the items checked again: {reused:?}, {cold:?}");
        assert_eq!(reused.code, 0, "{what}: {reused:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The item lint passes run side by side on the pool and report what one thread reports, in its
/// order.
#[test]
fn the_item_lint_passes_report_alike_on_any_thread_count() {
    if std::env::var_os(CHILD).is_some() { return; }
    let mut lib = String::from("#![warn(redundant_lifetimes)]\n#[deprecated] pub struct Old;\n");
    for i in 0..40 {
        lib.push_str(&format!("pub struct bad_name{i};\npub fn Shout{i}(_o: Old) {{}}\npub fn redundant{i}<'a: 'static>(_x: &'a u8) {{}}\nextern \"C\" {{ pub fn ffi{i}(x: (u8, u8)); }}\n"));
    }
    let dir = package("lint-passes", &[("lib.rs", &lib), ("bin.rs", "fn main() {}\n")]);
    let one = check_in_child(&dir, false, &[("RELAX_JOBS", "1")]);
    let many = check_in_child(&dir, false, &[("RELAX_JOBS", "8")]);
    assert_eq!((&one.diags, one.code), (&many.diags, many.code), "one job, then eight");
    for what in ["should have an upper camel case name", "should have a snake case name", "deprecated", "redundant", "is not FFI-safe"] {
        assert!(many.diags.iter().filter(|d| d.contains(what)).count() >= 40, "{what}: {} diagnostics", many.diags.len());
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A workspace whose members `mid` and `app_pkg` an app check checks, `app_pkg` on `mid` and on
/// `dep` outside the workspace, which it does not check. One cache serves the checks.
struct Incr2b(std::path::PathBuf);

/// One check of `Incr2b`: its exit code, its diagnostic lines, sorted, and its stderr.
struct Incr2bRun { code: i32, diags: Vec<String>, stderr: String }

impl Incr2b {
    fn new(name: &str, mid: &str, app: &str, dep: &str) -> Incr2b {
        let this = Incr2b(package(name, &[]));
        this.write("ws/Cargo.toml", "[workspace]\nmembers = [\"mid\", \"app\"]\nresolver = \"2\"\n");
        this.write("ws/mid/Cargo.toml", "[package]\nname = \"mid\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n");
        this.write("ws/app/Cargo.toml", "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\nmid = { path = \"../mid\" }\ndep = { path = \"../../dep\" }\n");
        this.write("dep/Cargo.toml", "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n");
        this.write("ws/mid/lib.rs", mid);
        this.write("ws/app/lib.rs", app);
        this.write("dep/lib.rs", dep);
        this
    }

    fn write(&self, file: &str, src: &str) {
        let path = self.0.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, src).unwrap();
    }

    /// Adds the proc-macro crate `pm` beside the workspace, a dependency of `app_pkg` and of `dep`:
    /// the attribute `boom` panics, `same` gives its item back. Only the sysroot's `proc_macro`.
    fn with_pm(self) -> Incr2b {
        self.write("pm/Cargo.toml", "[package]\nname = \"pm\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\nproc-macro = true\n");
        self.write("pm/lib.rs", "extern crate proc_macro;\nuse proc_macro::TokenStream;\n#[proc_macro_attribute]\npub fn boom(_attr: TokenStream, _item: TokenStream) -> TokenStream { panic!(\"boom\") }\n#[proc_macro_attribute]\npub fn same(_attr: TokenStream, item: TokenStream) -> TokenStream { item }\n");
        self.write("ws/app/Cargo.toml", "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\nmid = { path = \"../mid\" }\ndep = { path = \"../../dep\" }\npm = { path = \"../../pm\" }\n");
        self.write("dep/Cargo.toml", "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\npm = { path = \"../pm\" }\n");
        self
    }

    /// `makepad check app_pkg` (app_check_child) with the variables `env`.
    fn check(&self, env: &[(&str, &str)]) -> Incr2bRun {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "check_reuse_tests::app_check_child", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(APP_CHILD, self.0.join("ws")).env("RELAX_CACHE_DIR", self.0.join("cache")).env("RELAX_BOOT_TRACE", "1").env("RELAX_CHECK_TIMES", "1")
            .env_remove(APP_WORKSPACE).env_remove(APP_ROOT_ONLY).env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_WORKSPACE").env_remove("RELAX_CACHE").env_remove("RELAX_CHECK_EAGER");
        for (k, v) in env { command.env(k, v); }
        let out = crate::test_child::output(&mut command);
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
        // (a failed hosted expansion is reported as `internal: <file>: derive(..) failed: ..`)
        assert!(!stderr.contains("panicked at") && !stderr.lines().any(|l| l.contains("internal:") && !l.contains(") failed: ")), "a panic or internal error: {stderr}");
        let code = stderr.lines().find_map(|l| l.strip_prefix("app child exit ")).map(|c| c.parse().unwrap()).expect("the child's exit line");
        let mut diags: Vec<String> = stderr.lines().filter(|l| l.contains(": warning: ") || l.contains(": error") || l.contains(": E0")).map(str::to_string).collect();
        diags.sort();
        Incr2bRun { code, diags, stderr: stderr.into_owned() }
    }

    /// The check of every crate, nothing reused (RELAX_CACHE=verify: every checked crate loads
    /// and is checked again): what `run` must have printed.
    fn agrees_with_a_check_of_every_crate(&self, run: &Incr2bRun, what: &str) {
        let cold = self.check(&[("RELAX_CACHE", "verify")]);
        assert_eq!((&run.diags, run.code), (&cold.diags, cold.code), "{what}: reused\n{}\ncold\n{}", run.stderr, cold.stderr);
    }

    /// The collected image files in the cache.
    fn collected_graphs(&self) -> usize {
        fn walk(dir: &std::path::Path, n: &mut usize) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = e.path();
                if path.is_dir() { walk(&path, n); }
                else if e.file_name().to_string_lossy().starts_with("collected_graph-") { *n += 1; }
            }
        }
        let mut n = 0;
        walk(&self.0.join("cache"), &mut n);
        n
    }
}

impl Drop for Incr2b {
    fn drop(&mut self) {
        if !std::thread::panicking() { let _ = std::fs::remove_dir_all(&self.0); }
    }
}

impl Incr2bRun {
    /// (kept, all) of the restore's line "relax collected: prefix K of N crates, ends at <crate> (", and that crate.
    fn prefix(&self) -> Option<(usize, usize, &str)> {
        let l = self.stderr.lines().rev().find_map(|l| l.strip_prefix("relax collected: prefix "))?;
        let (kept, rest) = l.split_once(" of ")?;
        let (all, rest) = rest.split_once(" crates, ends at ")?;
        Some((kept.parse().ok()?, all.parse().ok()?, rest.split(' ').next()?))
    }

    fn fell_back(&self) -> bool { self.stderr.contains("kept crates have no verdict to reuse") }

    /// How often the load said its derive failures, and how many it counted the last time.
    fn derive_failures(&self) -> (usize, usize) {
        let said: Vec<&str> = self.stderr.lines().filter_map(|l| l.strip_prefix("relax: derive failures: ")).collect();
        (said.len(), said.last().and_then(|l| l.split(' ').next()).and_then(|n| n.parse().ok()).unwrap_or(0))
    }

    /// The check ended after its load: no declaration collection, no unit, no image written.
    fn ended_after_the_load(&self) -> bool {
        self.stderr.contains("relax check: every verdict reused after a load") && !self.stderr.contains("relax check: boot snapshot") && !self.stderr.contains("collected program recorded")
    }
}

fn incr2b_parent() -> bool {
    std::env::var_os(CHILD).is_none() && std::env::var_os(EARLY_CHILD).is_none() && std::env::var_os(APP_CHILD).is_none() && std::env::var_os(TARGET_CHILD).is_none()
}

#[test]
fn incr2c_prefix_records_reuses_stores_and_ledgers_across_restore_and_rejects_moved_crate_store() {
    isolated_test!(incr2c_prefix_records_reuses_stores_and_ledgers_across_restore_and_rejects_moved_crate_store);
    use crate::cache::{Cache, ColdFront, FrontImages, Mode};
    use crate::crate_image::CrateImages;
    use std::sync::Arc;

    let dir = package("incr2c-prefix", &[]);
    let root = dir.join("store");
    std::env::set_var("RELAX_CACHE_DIR", &root);
    let mut session = crate::Session::default();
    session.options.source_eager = true;
    let sess = Arc::new(session);
    let images = FrontImages::open(&sess.options).unwrap();
    let late = dir.join("input.txt");
    std::fs::write(&late, b"before").unwrap();
    let pre: Vec<_> = ["pad0", "pad1", "pad2", "leaf"].into_iter().map(|name| {
        let path = dir.join(format!("{name}.rs"));
        std::fs::write(&path, "pub fn value() -> u32 { 1 }").unwrap();
        crate::sip::note_late_input(name, crate::sip::LATE_FILE, late.to_str().unwrap(), Some(b"before"));
        crate::preload::PreCrate { name: name.into(), root: path.to_str().unwrap().into(), edition: 2021,
            cfg: crate::cfg::CfgSet::host(&sess, &[]), deps: vec![], image_deps: vec![], image_dep_names: vec![],
            is_bin: false, harness: false, proc_macro: false }
    }).collect();
    let load = || {
        let mut prog = crate::program::Program::new(&sess);
        prog.record_front = true;
        prog.front_sink = images.sink();
        prog.preload_images(pre.clone(), Some(&images));
        for c in &pre { prog.load_crate(&c.name, &c.root, c.edition, c.cfg.clone(), vec![]).unwrap(); }
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        prog
    };
    ColdFront::default().finish_in(&mut load(), root.join("cache"));
    let prog = load();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let unit = crate::jit::Unit::new(prog, tcx, 0);
    let mut cache = Cache::open_in(&unit, Mode::On, root.clone()).unwrap();
    cache.record_collected(&unit.prog, &unit.tcx).unwrap();
    let (_, _, proof) = images.restore_collected(&sess, &pre).unwrap();
    let image_leaf = proof.unwrap().front_store(3).unwrap().path.clone();

    // Advance only the graph. The collected image still needs the old leaf's files.
    std::fs::write(&pre[3].root, "pub fn value() -> u32 { 20 }").unwrap();
    ColdFront::default().finish_in(&mut load(), root.join("cache"));
    images.reload_crates(vec![(pre[3].name.clone(), pre[3].root.clone())]);
    let stash = || {
        assert_eq!(images.load_order(&pre, 3).unwrap(), [0, 1, 2, 3]);
        let stores = images.stashed_front_stores();
        assert_eq!(stores.len(), pre.len());
        assert_ne!(stores[3].upgrade().unwrap().path, image_leaf, "the image and graph name different leaf stores");
        stores
    };
    let abandoned = stash();
    images.end_load();
    assert!(abandoned.iter().all(|s| s.upgrade().is_none()), "ending a load releases its unused stash");
    let stores = stash();
    // A second ledger validation on any kept crate would now refuse the restore.
    // Replay must still publish the input and hash each prefix record actually read.
    crate::sip::reset_late();
    std::fs::write(&late, b"after").unwrap();
    let (kept, _, proof) = images.restore_collected(&sess, &pre).expect("restore using the image's leaf and the kept ledgers");
    assert_eq!(kept.crates.len(), 3);
    let proof = proof.unwrap();
    let replayed = crate::sip::late_inputs();
    for (i, c) in pre[..3].iter().enumerate() {
        assert!(Arc::ptr_eq(&stores[i].upgrade().unwrap(), proof.front_store(i).unwrap()), "{} was opened twice", c.name);
        assert!(replayed.contains(&(c.name.clone(), crate::sip::LATE_FILE, late.to_str().unwrap().into(),
            crate::sip::late_hash(Some(b"before")))), "{}'s validated ledger was not replayed", c.name);
    }
    assert!(proof.front_store(3).is_none());
    assert!(images.stashed_front_stores().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn incr2c_negative_attr_summary_catches_sibling_duplicate_symbols_and_global_allocator_conflict() {
    if !incr2b_parent() { return; }
    let symbol = "#[no_mangle] pub fn dup() {}";
    let allocator = "#[global_allocator] static ALLOC: std::alloc::System = std::alloc::System;";
    let ws = Incr2b::new("incr2c-attrs", symbol, "pub fn app() {}", allocator);
    ws.write("ws/Cargo.toml", "[workspace]\nmembers = [\"mid\", \"sibling\", \"app\"]\nresolver = \"2\"\n");
    ws.write("ws/sibling/Cargo.toml", "[package]\nname = \"sibling\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n");
    ws.write("ws/sibling/lib.rs", "pub fn ordinary() {}");
    let manifest = std::fs::read_to_string(ws.0.join("ws/app/Cargo.toml")).unwrap()
        + "sibling = { path = \"../sibling\" }\n";
    ws.write("ws/app/Cargo.toml", &manifest);
    let first = ws.check(&[]);
    assert_eq!(first.code, 0, "the first sibling exports dup: {}", first.stderr);
    ws.write("ws/sibling/lib.rs", symbol);
    let second = ws.check(&[]);
    assert_eq!(second.code, 0, "the second sibling exports dup in a separate library: {}", second.stderr);

    // Keep the libraries' sources and checked set. A fresh binary now links both
    // exports and supplies its own allocator alongside its retained dependency's.
    ws.write("ws/app/Cargo.toml", &manifest.replace("[lib]", "[[bin]]\nname = \"app_pkg\""));
    ws.write("ws/app/lib.rs", &format!("{allocator}\nfn main() {{ mid::dup(); sibling::dup(); }}"));
    let linked = ws.check(&[]);
    assert_ne!(linked.code, 0, "{}", linked.stderr);
    assert!(unchanged_crates(&linked.stderr) >= 2, "both clean siblings participate: {}", linked.stderr);
    let (kept, _, _) = linked.prefix().expect(&linked.stderr);
    assert!(kept > 3, "the allocator dependency preceding the workspace crates was retained: {}", linked.stderr);
    let ((facts, crates), _) = linked.summary_hits();
    assert_eq!(facts, crates - 1, "only the fresh binary lacks cached attribute facts: {}", linked.stderr);
    for error in ["symbol `dup` is already defined", "in this crate conflicts with global allocator in: dep"] {
        assert_eq!(linked.diags.iter().filter(|d| d.contains(error)).count(), 1, "{error}: {}", linked.stderr);
    }
    ws.agrees_with_a_check_of_every_crate(&linked, "both siblings and the dependency allocator linked into a binary");
}

/// The load order's tiers (run.rs tiered_order): the published crates lead, the framework's path
/// crates follow, then the app's, the root package's last; a crate is in no lower tier than a
/// dependency (a framework crate on an app crate loads with the app's, one on the root with the
/// root's), every dependency loads before its dependents, and each tier keeps the order it came in.
#[test]
fn incr2b_tiered_topo_order_places_registry_before_workspace_and_root_last() {
    // 0 reg_a (published), 1 framework (on 0), 2 reg_b (published), 3 app_lib (the app's, on 1),
    // 4 root (on 3, 2), 5 tool (framework), 6 framework crate on the app's 3, 7 one on the root
    let deps: Vec<Vec<usize>> = vec![vec![], vec![0], vec![], vec![1], vec![3, 2], vec![], vec![3], vec![4]];
    let tier = vec![1, 2, 1, 3, 4, 2, 2, 2];
    let topo = [0, 1, 3, 2, 4, 5, 6, 7];
    let order = crate::run::tiered_order(&topo, &deps, tier);
    assert_eq!(order, [0, 2, 1, 5, 3, 6, 4, 7], "published, framework, app (and what depends on it), root (and what depends on it)");
    let at = |c: usize| order.iter().position(|&x| x == c).unwrap();
    for (c, ds) in deps.iter().enumerate() {
        for &d in ds { assert!(at(d) < at(c), "crate {c} loads before its dependency {d}: {order:?}"); }
    }
    // an order that is tiered already stays as it is
    assert_eq!(crate::run::tiered_order(&order, &deps, vec![1, 2, 1, 3, 4, 2, 2, 2]), order);
}

/// An edit of the app's leaf crate over a warm verdict store: the load keeps every other crate
/// from the collected image, the checked `mid` among them (its verdict is reused: no lint reads
/// its uses), and loads the edited crate alone. The check prints what a check of every crate
/// prints, `mid`'s stored diagnostic among them. A cold store's check loads the checked crates
/// again, as before.
#[test]
fn incr2b_leaf_edit_retains_clean_checked_crates_and_rebuilds_only_edited_crate() {
    if !incr2b_parent() { return; }
    let app = |unused: &str| format!("pub fn top() -> u32 {{ mid::value() + dep::value() }}\nfn {unused}() {{}}\n");
    let ws = Incr2b::new("incr2b-leaf", "pub fn value() -> u32 { 1 }\nfn unused_mid() {}\n", &app("unused_a"), "pub fn value() -> u32 { 7 }\n");
    let named = |r: &Incr2bRun, name: &str| r.diags.iter().any(|d| d.contains(name));
    let cold = ws.check(&[]);
    assert!(cold.code == 0 && named(&cold, "unused_mid") && named(&cold, "unused_a") && cold.prefix().is_none(), "{}", cold.stderr);
    for (before, now) in [("unused_a", "unused_b"), ("unused_b", "unused_c")] {
        ws.write("ws/app/lib.rs", &app(now));
        let r = ws.check(&[]);
        let Some((kept, all, ends)) = r.prefix() else { panic!("the edit to {now}: no prefix restored: {}", r.stderr) };
        assert_eq!((all - kept, ends), (1, "app_pkg"), "the edit to {now}: only the edited crate loads again: {}", r.stderr);
        assert!(!r.fell_back() && unchanged_crates(&r.stderr) == 1, "the edit to {now}: `mid`'s verdict is reused: {}", r.stderr);
        assert!(r.code == 0 && named(&r, "unused_mid") && named(&r, now) && !named(&r, before), "the edit to {now}: {}", r.stderr);
        ws.agrees_with_a_check_of_every_crate(&r, now);
    }
    assert_eq!(ws.collected_graphs(), 1, "the leaf edits write no collected image");
}

/// A checked crate whose verdict is not reused although its files are unchanged is never linted
/// from the collected image, whose crates hold no import uses. A file one of `mid`'s fn bodies
/// includes changes (a late input): `mid` loads again and its lints read the uses that load
/// recorded -- the unused import is reported once, the import a body uses is not, exactly as a
/// check of every crate reports them. And a kept crate with no verdict at all (its last check
/// failed, and the image recorded since holds it as it is): the load keeps it, the check finds no
/// verdict, starts again and loads it, and prints what a check of every crate prints.
#[test]
fn incr2b_restored_checked_crate_late_input_miss_falls_back_with_exact_unused_import_lints() {
    if !incr2b_parent() { return; }
    let mid = |more: &str| format!("use std::collections::HashMap;\nuse std::collections::BTreeMap as Tree;\npub fn value() -> u32 {{ let t: Tree<u8, u8> = Tree::new(); t.len() as u32 + include_str!(\"data.txt\").len() as u32 }}\n{more}");
    let app = |n: u32| format!("pub fn top() -> u32 {{ mid::value() + dep::value() + {n} }}\n");
    let ws = Incr2b::new("incr2b-late", &mid(""), &app(1), "pub fn value() -> u32 { 7 }\n");
    ws.write("ws/mid/data.txt", "one");
    let unused = |r: &Incr2bRun| r.diags.iter().filter(|d| d.contains("unused import")).cloned().collect::<Vec<_>>();
    let no_false_lint = |r: &Incr2bRun| !r.diags.iter().any(|d| d.contains("BTreeMap") || d.contains("Tree"));
    let cold = ws.check(&[]);
    assert!(cold.code == 0 && unused(&cold).len() == 1 && unused(&cold)[0].contains("HashMap") && no_false_lint(&cold), "{}", cold.stderr);
    // a leaf edit: `mid` is kept, its stored diagnostic printed
    ws.write("ws/app/lib.rs", &app(2));
    let leaf = ws.check(&[]);
    assert!(leaf.prefix().is_some_and(|(kept, all, ends)| all - kept == 1 && ends == "app_pkg") && !leaf.fell_back(), "{}", leaf.stderr);
    assert_eq!((&leaf.diags, leaf.code), (&cold.diags, 0), "{}", leaf.stderr);
    // the included file changes: `mid` has no verdict for the new text, and loads again
    ws.write("ws/mid/data.txt", "another");
    let late = ws.check(&[]);
    assert_eq!(unchanged_crates(&late.stderr), 1, "`mid` is checked again: {}", late.stderr);
    assert_eq!((&late.diags, late.code), (&cold.diags, 0), "the lints of the crate loaded again: {}", late.stderr);
    assert!(unused(&late).len() == 1 && no_false_lint(&late), "{:?}", late.diags);
    ws.agrees_with_a_check_of_every_crate(&late, "after the included file changed");
    // `mid` fails its check (no verdict is stored), then an edit of `dep` moves the load order
    // and the check records the image again, `mid` in it as it is now
    ws.write("ws/mid/lib.rs", &mid("pub fn bad() -> u32 { \"text\" }\n"));
    let failed = ws.check(&[]);
    assert!(failed.code != 0 && failed.diags.iter().any(|d| d.contains("E0308")), "{}", failed.stderr);
    ws.write("dep/lib.rs", "pub fn value() -> u32 { 8 }\n");
    let moved = ws.check(&[]);
    assert_eq!((&moved.diags, moved.code), (&failed.diags, failed.code), "{}", moved.stderr);
    // nothing changed: the load keeps `mid`, which has no verdict to reuse
    let again = ws.check(&[]);
    assert!(again.fell_back(), "the kept crate without a verdict loads again: {}", again.stderr);
    assert_eq!((&again.diags, again.code), (&failed.diags, failed.code), "the check that started again: {}", again.stderr);
    assert!(no_false_lint(&again), "{:?}", again.diags);
    ws.agrees_with_a_check_of_every_crate(&again, "with a kept crate that has no verdict");
    // fixed: its verdict is stored, and the next leaf edit keeps and reuses it
    ws.write("ws/mid/lib.rs", &mid(""));
    let fixed = ws.check(&[]);
    assert_eq!((&fixed.diags, fixed.code), (&cold.diags, 0), "{}", fixed.stderr);
    ws.write("ws/app/lib.rs", &app(3));
    let after = ws.check(&[]);
    assert!(!after.fell_back() && unchanged_crates(&after.stderr) == 1, "{}", after.stderr);
    assert_eq!((&after.diags, after.code), (&cold.diags, 0), "{}", after.stderr);
}

/// Edits of a fn body of a dependency the check does not check, one after another: every verdict
/// is reused as stored (the dependency's interface stands), so each check ends after its load --
/// no declaration collection, no snapshot, no collected image written again (one image file stays
/// in the cache) -- and prints the stored diagnostics. A signature edit of the dependency is no
/// such check: its error is reported.
#[test]
fn dep_edit_body_only_hits_full_reuse_fast_exit() {
    if !incr2b_parent() { return; }
    let dep = |n: u32| format!("pub fn value() -> u32 {{ {n} }}\n");
    let ws = Incr2b::new("incr2b-dep", "pub fn value() -> u32 { 1 }\nfn unused_mid() {}\n", "pub fn top() -> u32 { mid::value() + dep::value() }\nfn unused_app() {}\n", &dep(7));
    let cold = ws.check(&[]);
    assert!(cold.code == 0 && cold.diags.len() == 2 && !cold.ended_after_the_load(), "{}", cold.stderr);
    // Even the first edit, which reorders the load, can use the existing collected prefix.
    ws.write("dep/lib.rs", &dep(8));
    let first = ws.check(&[]);
    assert!(first.stderr.contains("relax collected: load order keeps") && first.ended_after_the_load(), "the first body edit ends after the load: {}", first.stderr);
    assert_eq!((&first.diags, first.code), (&cold.diags, 0), "the first body edit: {}", first.stderr);
    ws.agrees_with_a_check_of_every_crate(&first, "first reordered dependency body edit");
    for n in [9, 10, 11] {
        ws.write("dep/lib.rs", &dep(n));
        let r = ws.check(&[]);
        assert!(r.ended_after_the_load(), "body edit {n}: the check ends after the load: {}", r.stderr);
        assert_eq!((&r.diags, r.code), (&cold.diags, 0), "body edit {n}: {}", r.stderr);
        assert_eq!(ws.collected_graphs(), 1, "body edit {n}: no collected image is written again, and the replaced one is gone");
    }
    // nothing changed: the early record of the last of them
    let same = ws.check(&[]);
    assert!(same.stderr.contains("early record") && same.stderr.contains(": current"), "{}", same.stderr);
    assert_eq!((&same.diags, same.code), (&cold.diags, 0), "{}", same.stderr);
    ws.write("dep/lib.rs", "pub fn value() -> u64 { 7 }\n");
    let sig = ws.check(&[]);
    assert!(sig.code != 0 && !sig.ended_after_the_load() && sig.diags.iter().any(|d| d.contains("E0308")), "{}", sig.stderr);
}

/// Warm the workspace and check a reordered dependency body containing local declarations.
fn incr2b_warm_dep_body(ws: &Incr2b, dep: &dyn Fn(&str) -> String) -> Incr2bRun {
    let cold = ws.check(&[]);
    assert!(cold.code == 0, "{}", cold.stderr);
    ws.write("dep/lib.rs", &dep("8"));
    let first = ws.check(&[]);
    assert_eq!((&first.diags, first.code), (&cold.diags, 0), "{}", first.stderr);
    ws.write("dep/lib.rs", &dep("fn local() -> u32 { 4 } const FIVE: u32 = 5; local() + FIVE"));
    let warm = ws.check(&[]);
    assert!(warm.ended_after_the_load(), "a body with a local fn and constant: the check ends after the load: {}", warm.stderr);
    assert_eq!((&warm.diags, warm.code), (&cold.diags, 0), "{}", warm.stderr);
    cold
}

/// A hosted attribute that panics on a fn local to a body of the unchecked `dep`: its interface
/// stands and every verdict is reused, yet the check fails as a check of every crate does (a
/// failed expansion leaves its items out), says the failure once, and does not end after its
/// load. Nor does the next check of the same files replay a passing record.
#[test]
fn incr2b_fast_exit_refuses_a_failed_macro_expansion_in_a_dependency_body() {
    if !incr2b_parent() { return; }
    let dep = |body: &str| format!("pub fn value() -> u32 {{ {body} }}\n");
    let ws = Incr2b::new("incr2b-boom", "pub fn value() -> u32 { 1 }\nfn unused_mid() {}\n", "pub fn top() -> u32 { mid::value() + dep::value() }\n", &dep("7")).with_pm();
    incr2b_warm_dep_body(&ws, &dep);
    // (an attribute that expands: still the fast exit)
    ws.write("dep/lib.rs", &dep("#[pm::same] fn local() -> u32 { 9 } local()"));
    let same = ws.check(&[]);
    assert!(same.code == 0 && same.ended_after_the_load() && same.derive_failures() == (0, 0), "an attribute that expands: {}", same.stderr);
    ws.write("dep/lib.rs", &dep("#[pm::boom] fn local() {} 10"));
    let boom = ws.check(&[]);
    assert!(boom.code != 0 && !boom.ended_after_the_load(), "the failed expansion fails the check: {}", boom.stderr);
    assert_eq!(boom.derive_failures(), (1, 1), "said once: {}", boom.stderr);
    let again = ws.check(&[]);
    assert!(again.code != 0 && !again.ended_after_the_load(), "the same files again: no passing record replays: {}", again.stderr);
    let every = ws.check(&[("RELAX_CACHE", "verify")]);
    // (a load that takes `dep` from its crate image parses nothing: the failure is then the
    // error its image holds in the item's place, not the load's line)
    assert!(every.code != 0 && every.stderr.contains("`boom` panic: boom"), "{}", every.stderr);
    // the errors and the exit code agree. (Not the warnings: a check that ends on a failed
    // expansion prints no reused crate's stored warnings, a check of every crate prints `mid`'s.)
    let errors = |r: &Incr2bRun| r.diags.iter().filter(|d| d.contains(": error")).cloned().collect::<Vec<_>>();
    assert_eq!((errors(&boom), boom.code), (errors(&every), every.code), "reused\n{}\nevery crate\n{}", boom.stderr, every.stderr);
    assert_eq!((errors(&again), again.code), (errors(&every), every.code), "again\n{}\nevery crate\n{}", again.stderr, every.stderr);
}

/// A struct with an unknown field type local to a fn body of the unchecked `dep`, directly and in
/// a module written in the body: the body is a hole of `dep`'s interface, which stands, but
/// declaration collection refuses the item. The check collects, and reports what a check of every
/// crate reports; so does the next one of the same files. A local trait is collected too (its
/// bounds are lowered), whatever a check of every crate says of it.
#[test]
fn incr2b_fast_exit_refuses_a_body_local_declaration_error_in_a_dependency() {
    if !incr2b_parent() { return; }
    let dep = |body: &str| format!("pub fn value() -> u32 {{ {body} }}\n");
    let ws = Incr2b::new("incr2b-local", "pub fn value() -> u32 { 1 }\nfn unused_mid() {}\n", "pub fn top() -> u32 { mid::value() + dep::value() }\n", &dep("7"));
    incr2b_warm_dep_body(&ws, &dep);
    for (what, body, fails) in [
        ("a local struct", "struct Bad { x: NoSuchType } 9", true),
        ("a struct of a local module", "mod inner { pub struct Bad { pub x: NoSuchType } } 10", true),
        ("a local trait", "trait Local: NoSuchBound {} 11", false),
    ] {
        ws.write("dep/lib.rs", &dep(body));
        let r = ws.check(&[]);
        assert!(!r.ended_after_the_load(), "{what}: the check collects its declarations: {}", r.stderr);
        let again = ws.check(&[]);
        let every = ws.check(&[("RELAX_CACHE", "verify")]);
        assert!(!fails || every.code != 0 && every.stderr.contains("NoSuchType"), "{what}: {}", every.stderr);
        assert_eq!((&r.diags, r.code), (&every.diags, every.code), "{what}: reused\n{}\nevery crate\n{}", r.stderr, every.stderr);
        assert_eq!((&again.diags, again.code), (&every.diags, every.code), "{what}, the same files again\n{}\nevery crate\n{}", again.stderr, every.stderr);
    }
}

/// The check that starts again (a kept `mid` has no verdict: its last check failed) after a load
/// that parsed the edited `app_pkg`: an empty `#[cfg_attr]` and a hosted attribute that panics
/// there are recorded by both loads. The abandoned load leaves nothing behind -- each is reported
/// once, as a check of every crate reports them -- and the load after it parses the crate again
/// instead of restoring what the abandoned one parsed.
#[test]
fn incr2b_check_that_starts_again_reports_the_abandoned_loads_macro_diagnostics_once() {
    if !incr2b_parent() { return; }
    let mid = |more: &str| format!("pub fn value() -> u32 {{ 1 }}\n{more}");
    let app = |attr: &str, local: &str, n: u32| format!("{attr}pub fn top() -> u32 {{ {local}mid::value() + dep::value() + {n} }}\n");
    let ws = Incr2b::new("incr2b-again", &mid(""), &app("", "", 1), "pub fn value() -> u32 { 7 }\n").with_pm();
    let empties = |r: &Incr2bRun| r.diags.iter().filter(|d| d.contains("`#[cfg_attr]` does not expand to any attributes")).count();
    let cold = ws.check(&[]);
    assert!(cold.code == 0, "{}", cold.stderr);
    // `mid` fails its check (no verdict is stored), then an edit of `dep` moves the load order
    // and the check records the image again, `mid` in it as it is now
    ws.write("ws/mid/lib.rs", &mid("pub fn bad() -> u32 { \"text\" }\n"));
    let failed = ws.check(&[]);
    assert!(failed.code != 0 && failed.diags.iter().any(|d| d.contains("E0308")), "{}", failed.stderr);
    ws.write("dep/lib.rs", "pub fn value() -> u32 { 8 }\n");
    let moved = ws.check(&[]);
    assert_eq!((&moved.diags, moved.code), (&failed.diags, failed.code), "{}", moved.stderr);
    // the leaf edit: its load keeps `mid` and parses `app_pkg`, then the check starts again
    ws.write("ws/app/lib.rs", &app("#[cfg_attr(all(),)]\n", "#[pm::boom] fn local() {} ", 2));
    let r = ws.check(&[]);
    assert!(r.fell_back(), "the kept crate without a verdict loads again: {}", r.stderr);
    assert_eq!(r.derive_failures(), (1, 1), "the failed expansion is said once: {}", r.stderr);
    assert_eq!(empties(&r), 1, "the empty cfg_attr is reported once: {:?}\n{}", r.diags, r.stderr);
    let every = ws.check(&[("RELAX_CACHE", "verify")]);
    assert_eq!((every.derive_failures(), empties(&every)), ((1, 1), 1), "{}", every.stderr);
    assert_eq!((&r.diags, r.code), (&every.diags, every.code), "reused\n{}\nevery crate\n{}", r.stderr, every.stderr);
    // the files as they were before the failures: the stores the check that started again left
    // serve the checks after it (nothing of the abandoned load was written)
    ws.write("ws/mid/lib.rs", &mid(""));
    ws.write("ws/app/lib.rs", &app("#[cfg_attr(all(),)]\n", "", 3));
    let fixed = ws.check(&[]);
    assert!(fixed.code == 0 && fixed.derive_failures() == (0, 0) && empties(&fixed) == 1, "{}", fixed.stderr);
    ws.agrees_with_a_check_of_every_crate(&fixed, "after the fix");
}


impl Incr2b {
    fn mid_uses_dep(&self) {
        let path = "ws/mid/Cargo.toml";
        let manifest = std::fs::read_to_string(self.0.join(path)).unwrap();
        self.write(path, &(manifest + "[dependencies]\ndep = { path = \"../../dep\" }\n"));
    }

    /// The same sources in a small imaged program. Reopen its verdict store directly
    /// to observe an interface hit before the checker asks for a table or a body base.
    fn imaged_chain(&self) -> (crate::program::Program, [u32; 3]) {
        let sess = std::sync::Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&sess);
        prog.front_sink = Some(crate::cache::FrontSink::for_dir(&self.0.join("images")));
        let mut crates = [0; 3];
        let mut deps = Vec::new();
        for (i, (name, file)) in [("dep", "dep/lib.rs"), ("mid", "ws/mid/lib.rs"), ("app_pkg", "ws/app/lib.rs")].into_iter().enumerate() {
            let path = self.0.join(file);
            crates[i] = prog.load_crate_deferred(name, path.to_str().unwrap(), 2021, crate::program_cfg(&sess, &[]), deps.clone()).unwrap();
            deps.push((prog.syms.intern(name), crates[i]));
        }
        prog.resolve_imports();
        (prog, crates)
    }

    fn reuse(&self, prog: &crate::program::Program, crates: &[u32; 3], mode: crate::cache::Mode) -> crate::check_reuse::Reuse {
        crate::check_reuse::Reuse::open_in(prog, crates[2], crates, &self.0.join("store"), mode)
            .expect("eligible imaged chain")
    }
}

impl Incr2bRun {
    /// The crates a check reports as unchanged since a passing check (0 when it reuses none: no
    /// line is printed then).
    fn hits(&self) -> usize {
        let Some(l) = self.stderr.lines().rev().find(|l| l.contains("crates unchanged since a passing check")) else { return 0 };
        l.strip_prefix("relax check: ").and_then(|r| r.split(' ').next()).and_then(|n| n.parse().ok()).expect(&self.stderr)
    }

    fn summary_hits(&self) -> ((usize, usize), (usize, usize)) {
        let row = self.stderr.lines().rev().find_map(|s| s.strip_prefix("relax check: reuse summaries: ")).expect(&self.stderr);
        let (facts, ifaces) = row.split_once(" crate facts, ").unwrap();
        let counts = |s: &str| { let (a, b) = s.split_once('/').unwrap(); (a.parse().unwrap(), b.parse().unwrap()) };
        (counts(facts), counts(ifaces.strip_suffix(" interfaces").unwrap()))
    }
}

/// A hosted proc macro's mark is not an input: the store stays open, the crate that ran it gets
/// no verdict (cold or warm), a clean sibling records and hits its own, and std's clean record
/// is still made and found. Editing the sibling, or a crate it depends on, still misses it.
#[test]
fn untracked_macro_in_the_checked_crate_keeps_the_store_and_skips_only_its_verdict() {
    isolated_test!(untracked_macro_in_the_checked_crate_keeps_the_store_and_skips_only_its_verdict);
    use crate::cache::Mode;
    let ws = Incr2b::new("incr2c-untracked", "pub fn f() {}", "pub fn g() {}", "pub fn h() {}");
    let (mut prog, crates) = ws.imaged_chain();
    let store = ws.0.join("store");
    let open = |prog: &crate::program::Program, mode: Mode| crate::check_reuse::Reuse::open_in(prog, crates[2], &crates, &store, mode);
    assert!(open(&prog, Mode::On).is_some());
    crate::crates::note_late_input_in(None, "app_pkg", 0, crate::pmhost::UNTRACKED_CALL, Some(crate::pmhost::UNTRACKED_MARK));
    assert!(open(&prog, Mode::ReadOnly).is_some(), "read-only keeps the store open too");
    let mut first = open(&prog, Mode::On).expect("the store stays open for a hosted macro's mark");
    assert!(!first.is_hit(crates[2]), "the crate that ran the macro has no verdict");
    let std_crates: [u32; 0] = [];
    let std_key = first.std_clean_key(&prog, crates[2], &std_crates, None).expect("std's key does not rest on the app's mark");
    first.sig_clean = true;
    first.record(&prog, &[], &[]);
    first.record_std_clean(std_key, &prog, &std_crates);
    first.flush_bodies(false);
    let mut warm = open(&prog, Mode::On).expect("warm");
    assert!(!warm.is_hit(crates[2]), "still no verdict for app_pkg");
    assert!(warm.is_hit(crates[1]) && warm.is_hit(crates[0]), "mid and dep recorded and hit their verdicts");
    assert!(warm.std_clean_hit(Some(std_key)), "std's clean record survives the app's mark");
    // the dep mid depends on edited: mid's interface-keyed closure changed
    let session = prog.session.clone();
    let dep = prog.file_crate.iter().position(|&c| c == crates[0]).unwrap();
    prog.files[dep] = std::sync::Arc::new(crate::parser::parse_owned(&session, b"pub fn f() {}\npub fn dep_changed() {}".to_vec(), 2021).unwrap());
    let after_dep = open(&prog, Mode::On).expect("dep edited");
    assert!(!after_dep.is_hit(crates[0]) && !after_dep.is_hit(crates[1]), "a shared dep's edit reaches both");
    // the clean sibling edited: its text is in its key, so it misses again
    let mid = prog.file_crate.iter().position(|&c| c == crates[1]).unwrap();
    prog.files[mid] = std::sync::Arc::new(crate::parser::parse_owned(&session, b"pub fn f() {}\npub fn changed() {}".to_vec(), 2021).unwrap());
    let edited = open(&prog, Mode::On).expect("edited");
    assert!(!edited.is_hit(crates[1]), "the edited sibling misses");
    assert!(!edited.is_hit(crates[0]), "its dep is still the edited one");
}

#[test]
fn incr2c_reuse_open_hits_cached_places_and_ifaces_for_restored_crates_and_matches_verify() {
    if !incr2b_parent() { return; }
    let app = |n| format!("pub fn top() -> u32 {{ mid::value() + {n} }}\nfn unused_app() {{}}\n");
    // A compressible alias list still has to be readable as a checked summary.
    let mut mid = String::from("pub fn value() -> u32 { 3 }\nfn unused_mid() {}\n");
    for i in 0..16 { mid.push_str(&format!("pub use value as exported_value_{i};\n")); }
    let ws = Incr2b::new("incr2c-open", &mid, &app(1), "pub fn value() {}\n");
    let cold = ws.check(&[]);
    assert_eq!(cold.code, 0, "{}", cold.stderr);
    ws.write("ws/app/lib.rs", &app(2));
    let warm = ws.check(&[]);
    let (kept, all, last) = warm.prefix().expect(&warm.stderr);
    assert_eq!((all - kept, last), (1, "app_pkg"));
    let ((facts, crates), (ifaces, tables)) = warm.summary_hits();
    assert_eq!(facts, crates - 1, "only the edited crate lacks facts: {}", warm.stderr);
    assert!(tables > 0 && ifaces == tables, "every dependency interface hits: {}", warm.stderr);
    let verify = ws.check(&[("RELAX_CACHE", "verify")]);
    let ((facts, _), (ifaces, _)) = verify.summary_hits();
    assert_eq!((facts, ifaces), (0, 0), "verify reads neither summary");
    let diagnostics = |run: &Incr2bRun| run.stderr.lines().filter(|l| l.contains(": warning: ") || l.contains(": error: ")).collect::<Vec<_>>().join("\n");
    assert_eq!((warm.code, diagnostics(&warm)), (verify.code, diagnostics(&verify)));
}

#[test]
fn incr2c_dep_adding_track_caller_const_fn_invalidates_dependent_iface_cache() {
    if !incr2b_parent() { return; }
    use crate::cache::Mode;
    let mid = "use dep::here as place;\npub fn pad() {}\npub const N: usize = place();\n";
    let ws = Incr2b::new("incr2c-caller", mid, "pub fn top() -> [u8; 3] { [0; mid::N] }\n", "pub const fn here() -> usize { 3 }\n");
    ws.mid_uses_dep();
    assert_eq!(ws.check(&[]).code, 0);
    let (mut prog, crates) = ws.imaged_chain();
    let mut before = ws.reuse(&prog, &crates, Mode::On);
    assert!(!before.crate_places(crates[1]).unwrap().matches_ident("place"));
    before.flush_bodies(false);
    let mid_file = prog.file_crate.iter().position(|&c| c == crates[1]).unwrap();
    assert!(ws.reuse(&prog, &crates, Mode::ReadOnly).digest(mid_file).is_none());
    ws.write("dep/lib.rs", "#[track_caller]\npub const fn here() -> usize { core::panic::Location::caller().line() as usize }\n");
    // Change only the dependency image. Every byte of mid's parse certificate stays put.
    let (edited, _) = ws.imaged_chain();
    let dep_file = prog.file_crate.iter().position(|&c| c == crates[0]).unwrap();
    prog.files[dep_file] = edited.files[dep_file].clone();
    let after = ws.reuse(&prog, &crates, Mode::ReadOnly);
    assert!(after.crate_places(crates[1]).unwrap().matches_ident("place"));
    assert!(after.digest(mid_file).is_some(), "the new effective places invalidate mid's interface");
    let tracked = ws.check(&[]);
    assert_eq!(tracked.code, 0, "{}", tracked.stderr);
    ws.write("ws/mid/lib.rs", &mid.replace("pad() {}", "pad() {\n}"));
    let shifted = ws.check(&[]);
    assert!(shifted.code != 0 && shifted.diags.iter().any(|d| d.contains("E0308")), "{}", shifted.stderr);
    ws.agrees_with_a_check_of_every_crate(&shifted, "the caller moved to line four");
}

#[test]
fn incr2c_dep_macro_expansion_change_invalidates_crate_parse_key_even_with_same_source_hash() {
    if !incr2b_parent() { return; }
    use crate::cache::Mode;
    let dep = |ty| format!("#[macro_export]\nmacro_rules! define {{ () => {{ #[unsafe(no_mangle)] pub fn made() -> {ty} {{ 1 }} }} }}\n");
    let ws = Incr2b::new("incr2c-macro", "dep::define!();\n", "pub fn top() -> u32 { mid::made() }\n", &dep("u32"));
    ws.mid_uses_dep();
    assert_eq!(ws.check(&[]).code, 0);
    let (prog, crates) = ws.imaged_chain();
    let mut cold = ws.reuse(&prog, &crates, Mode::On);
    cold.flush_bodies(false);
    let files = |p: &crate::program::Program| crate::check_reuse::files_by_crate(p)[crates[1] as usize].clone();
    let certificate = |p: &crate::program::Program| {
        crate::check_reuse::crate_parse_key(p, &crate::check_reuse::CrateFiles::index(p)[crates[1] as usize])
    };
    let authored = |p: &crate::program::Program| files(p).into_iter().filter(|f| !p.front_macro_fragments.contains(f))
        .map(|f| p.files[f].source_hash(&p.file_paths[f])).collect::<Vec<_>>();
    ws.write("dep/lib.rs", &dep("u64"));
    let (mut changed, _) = ws.imaged_chain();
    assert_eq!(authored(&prog), authored(&changed), "mid's own source did not change");
    assert_ne!(certificate(&prog).unwrap(), certificate(&changed).unwrap(), "a new expansion must miss the local facts key");
    let miss = ws.reuse(&changed, &crates, Mode::ReadOnly);
    assert!(files(&changed).iter().all(|&f| miss.digest(f).is_some()), "the expanded items were digested");
    use crate::check_reuse::CrateFacts;
    let mid = crates[1] as usize;
    assert_eq!(CrateFacts::read(&changed, mid, &files(&changed), true).attrs, CrateFacts::HAS_EXPORT_SYM,
        "an expanded unsafe(no_mangle) exports a symbol");
    // A newly appended fragment must be certified too, even when all other files have images.
    let pf = crate::parser::parse_owned(&changed.session, b"#[unsafe(global_allocator)] fn a() {} #[panic_handler] fn b() {}".to_vec(), 2021).unwrap();
    let f = changed.files.len();
    changed.files.push(std::sync::Arc::new(pf));
    assert!(certificate(&changed).is_none(), "inconsistent file metadata");
    changed.file_crate.push(crates[1]);
    changed.file_paths.push(changed.file_paths[files(&prog)[0]].clone());
    changed.front_macro_fragments.insert(f);
    assert!(certificate(&changed).is_none(), "a fragment without an image");
    assert_eq!(CrateFacts::read(&changed, mid, &[f], true).attrs, CrateFacts::HAS_GLOBAL_ALLOCATOR | CrateFacts::HAS_PANIC_HANDLER,
        "the authored predicates include an unsafe allocator attribute on a non-static");
    let error = ws.check(&[]);
    assert!(error.code != 0 && error.diags.iter().any(|d| d.contains("E0308")), "{}", error.stderr);
    ws.agrees_with_a_check_of_every_crate(&error, "the dependency macro changed mid's return type");
}

#[test]
fn incr2c_fresh_crate_hitting_iface_cache_materializes_digests_for_body_base() {
    if !incr2b_parent() { return; }
    use crate::cache::Mode;
    let ws = Incr2b::new("incr2c-body", "pub fn value() -> usize { fn nested() {} nested(); include_str!(\"data.txt\").len() }\n",
        "pub fn top() -> usize { mid::value() }\n", "pub fn dep() {}\n");
    ws.write("ws/mid/data.txt", "a");
    let cold = ws.check(&[]);
    assert_eq!(cold.code, 0, "{}", cold.stderr);
    let (mut prog, crates) = ws.imaged_chain();
    let mid = crates[1];
    let files = &crate::check_reuse::files_by_crate(&prog)[mid as usize];
    let mut first = ws.reuse(&prog, &crates, Mode::On);
    let data = ws.0.join("ws/mid/data.txt");
    crate::sip::note_late_input("mid", crate::sip::LATE_FILE | crate::sip::LATE_HOLE, data.to_str().unwrap(), Some(b"a"));
    first.sig_clean = true;
    first.record(&prog, &[], &[]);
    assert!(ws.reuse(&prog, &crates, Mode::ReadOnly).is_hit(mid), "mid has a verdict before the late input changes");
    ws.write("ws/mid/data.txt", "other");
    let store_state = || cache_files(&ws.0.join("store"));
    let stored = store_state();
    let mut fresh = ws.reuse(&prog, &crates, Mode::ReadOnly);
    assert!(!fresh.is_hit(mid) && files.iter().all(|&f| fresh.digest(f).is_none()), "fresh mid hit its interface");
    let mut oracle = ws.reuse(&prog, &crates, Mode::Verify);
    assert_eq!(fresh.body_base(&prog, mid).unwrap().key, oracle.body_base(&prog, mid).unwrap().key);
    for &f in files {
        let (got, expected) = (fresh.digest(f).unwrap(), oracle.digest(f).unwrap());
        assert_eq!(got.hole_spans(), expected.hole_spans());
        for i in 0..prog.files[f].ast.items.len() {
            let item = crate::ast::ItemId(i as u32);
            assert_eq!(got.hole_owner(item), expected.hole_owner(item));
        }
    }
    for r in [&mut fresh, &mut oracle] {
        r.record(&prog, &[], &[]);
        r.flush_bodies(false);
    }
    assert_eq!(store_state(), stored, "read-only and verify preserve the check store");
    // The checker can load a previously unseen child module between open and body_base.
    let mut before_load = ws.reuse(&prog, &crates, Mode::ReadOnly);
    prog.files.push(std::sync::Arc::new(crate::parser::parse_owned(&prog.session, b"pub fn child() {}".to_vec(), 2021).unwrap()));
    prog.file_crate.push(mid);
    prog.file_paths.push(ws.0.join("ws/mid/child.rs").to_str().unwrap().to_string());
    assert!(before_load.body_base(&prog, mid).is_none(), "a body verdict cannot cover declarations outside its opening interface");
    let changed = ws.check(&[]);
    ws.agrees_with_a_check_of_every_crate(&changed, "mid's late input changed");
}

/// A workspace check where the app runs a hosted proc macro: the app gets no verdict, the clean
/// sibling hits its own on the next check, and std's clean record is made and found.
#[test]
fn incr2c_untracked_macro_in_app_keeps_a_clean_siblings_and_stds_verdicts() {
    if !incr2b_parent() { return; }
    let ws = Incr2b::new("incr2c-untracked-std", "pub fn value() -> u32 { 3 }",
        "#[pm::same]\npub fn top() -> u32 { mid::value() }\n", "pub fn dep() {}").with_pm();
    let workspace = [(APP_WORKSPACE, "1")];
    let cold = ws.check(&workspace);
    assert_eq!(cold.code, 0, "{}", cold.stderr);
    assert_eq!(cold.hits(), 0, "{}", cold.stderr);
    assert!(cold.stderr.contains("an untracked proc macro"), "the app's hosted macro is untracked: {}", cold.stderr);
    let warm = ws.check(&workspace);
    assert_eq!(warm.code, 0, "{}", warm.stderr);
    assert!(warm.std_hit(), "std's verdict survives the app's untracked macro: {}", warm.stderr);
    assert_eq!(warm.hits(), 1, "mid hits, app_pkg has no verdict: {}", warm.stderr);
}

#[test]
fn incr2c_drop_all_compaction_preserves_crate_facts_ifaces_and_std_clean() {
    if !incr2b_parent() { return; }
    let app = |n| format!("pub fn top() -> u32 {{ mid::value() + {n} }}\n");
    let ws = Incr2b::new("incr2c-compact", "pub fn value() -> u32 { 3 }\n", &app(1), "pub fn dep() {}\n");
    assert_eq!(ws.check(&[]).code, 0);
    let dir = ws.0.join("cache/cache");
    let store = std::fs::read_dir(dir).unwrap().filter_map(Result::ok).map(|e| crate::store::base_path(&e.path()))
        .find(|p| p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.strip_prefix("check-").is_some_and(|h| h.len() == 16 && h.bytes().all(|c| c.is_ascii_hexdigit())))).unwrap();
    let obsolete = |key| crate::pack::NewEntry { key, kind: 1, payload: vec![] };
    crate::store::append(&store, (1..=256).map(obsolete).collect(), false).unwrap();
    ws.write("ws/app/lib.rs", &app(2));
    let compact = ws.check(&[]);
    assert_eq!(compact.code, 0, "{}", compact.stderr);
    assert!(crate::store::Store::open_unmarked(&store).unwrap().get_checked(1).is_none(), "compaction removed obsolete entries");
    ws.write("ws/app/lib.rs", &app(3));
    let next = ws.check(&[]);
    let ((facts, crates), (ifaces, tables)) = next.summary_hits();
    assert_eq!((facts, ifaces), (crates - 1, tables), "retained summaries after compaction: {}", next.stderr);
    assert!(tables > 0 && next.code == 0);
    assert!(compact.std_hit() && next.std_hit(), "compaction kept the std verdict: {}", next.stderr);
}


fn cache_files(root: &std::path::Path) -> Vec<(std::path::PathBuf, Option<std::time::SystemTime>, u128)> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let path = e.path();
            if e.file_type().unwrap().is_dir() {
                // `live/` and `passes/` hold Store::open GC-liveness markers, not cache data.
                if matches!(e.file_name().to_str(), Some("live" | "passes")) { continue; }
                dirs.push(path);
            } else {
                // `check-*.rcs` opens unmarked in readonly mode, so its mtime must not move either;
                // other stores stamp mtime via `mark_live` on read, so check their exact bytes.
                let is_check_store = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("check-"));
                let mtime = is_check_store.then(|| e.metadata().unwrap().modified().unwrap());
                files.push((path, mtime, crate::sip::hash_bytes(&std::fs::read(&e.path()).unwrap())));
            }
        }
    }
    files.sort();
    files
}

impl Incr2bRun {
    fn std_hit(&self) -> bool {
        let line = self.stderr.lines().find(|line| line.starts_with("relax check: std for the target:")).expect(&self.stderr);
        line.ends_with("(cached std check)")
    }
}

#[test]
fn incr2c_std_clean_skips_cache_open_on_warm_leaf_edit_and_failing_app_edit() {
    if !incr2b_parent() { return; }
    let app = |body: &str| format!("pub fn top() -> u32 {{ {body} }}\n");
    let ws = Incr2b::new("incr2c-std-leaf", "pub fn mid() {}", &app("false"), "pub fn dep() {}");
    let cold = ws.check(&[]);
    assert!(cold.code != 0 && !cold.std_hit(), "a failing app still checks std: {}", cold.stderr);
    ws.write("ws/app/lib.rs", &app("true"));
    let failing = ws.check(&[]);
    assert!(failing.code != 0 && failing.std_hit(), "the failed check recorded a clean std: {}", failing.stderr);
    ws.write("ws/app/lib.rs", &app("1"));
    let fixed = ws.check(&[]);
    assert!(fixed.code == 0 && fixed.std_hit(), "{}", fixed.stderr);
    ws.write("ws/app/lib.rs", &app("2"));
    let dir = ws.0.join("cache");
    let before = cache_files(&dir);
    let readonly = ws.check(&[("RELAX_CACHE", "readonly")]);
    assert!(readonly.code == 0 && readonly.std_hit(), "{}", readonly.stderr);
    let after = cache_files(&dir);
    let changed: Vec<_> = after.iter().filter(|file| before.binary_search(file).is_err())
        .map(|(p, ..)| p.strip_prefix(&dir).unwrap()).collect();
    let removed: Vec<_> = before.iter().filter(|(p, ..)| after.binary_search_by(|(q, ..)| q.cmp(p)).is_err())
        .map(|(p, ..)| p.strip_prefix(&dir).unwrap()).collect();
    assert!(changed.is_empty() && removed.is_empty(),
        "readonly cache files before/after: {}/{}; new or modified: {changed:?}; removed: {removed:?}", before.len(), after.len());
}

#[test]
fn incr2c_std_clean_invalidates_on_std_edit_feature_change_global_allocator_and_verify() {
    if !incr2b_parent() { return; }
    fn copy(src: &std::path::Path, dest: &std::path::Path) {
        std::fs::create_dir_all(dest).unwrap();
        for e in std::fs::read_dir(src).unwrap() {
            let e = e.unwrap();
            let out = dest.join(e.file_name());
            if e.file_type().unwrap().is_dir() { copy(&e.path(), &out); }
            else { std::fs::copy(e.path(), out).unwrap(); }
        }
    }
    let app = |n, alloc: &str| format!("{alloc}\npub fn top() -> u32 {{ {n} }}\n");
    let ws = Incr2b::new("incr2c-std-inputs", "pub fn mid() {}", &app(1, ""), "pub fn dep() {}");
    let sysroot = ws.0.join("sysroot");
    let src = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    for k in ["core", "alloc", "std", "proc_macro"] { copy(&src.join(k), &sysroot.join(k)); }
    let env = ("RELAX_CHECK_REUSE_TEST_STD", sysroot.to_str().unwrap());
    let check = |n, alloc: &str, want_hit, mode| {
        ws.write("ws/app/lib.rs", &app(n, alloc));
        let r = ws.check(&[env, ("RELAX_CACHE", mode)]);
        assert_eq!((r.code, r.std_hit()), (0, want_hit), "edit {n}, {mode}: {}", r.stderr);
    };
    check(1, "", false, "on");
    check(2, "", true, "on");
    check(3, "", false, "verify");
    let alloc = "#[global_allocator] static FIRST: std::alloc::System = std::alloc::System;";
    // A verify miss for a new allocator cannot seed the following ordinary lookup.
    check(4, alloc, false, "verify");
    check(5, alloc, false, "on");
    check(6, alloc, true, "on");
    check(7, &alloc.replace("FIRST", "SECOND"), false, "on");
    check(8, "#![feature(portable_simd)]", false, "on");

    let lib = sysroot.join("std/lib.rs");
    let original = std::fs::read_to_string(&lib).unwrap();
    let data = sysroot.join("std/width.txt");
    std::fs::write(&data, b"x").unwrap();
    std::fs::write(&lib, format!("{original}\npub fn checked_width() -> [u8; 1] {{ [0; include_bytes!(\"width.txt\").len()] }}\n")).unwrap();
    check(9, "", false, "on");
    check(10, "", true, "on");
    std::fs::write(data, b"xx").unwrap();
    ws.write("ws/app/lib.rs", &app(11, ""));
    let late = ws.check(&[env]);
    assert!(late.code != 0 && !late.std_hit() && late.stderr.contains("could not compile `std`"), "{}", late.stderr);

    std::fs::write(&lib, original + "\npub fn invalid_std_result() -> u32 { false }\n").unwrap();
    ws.write("ws/app/lib.rs", &app(12, ""));
    let bad = ws.check(&[env]);
    assert!(bad.code != 0 && !bad.std_hit() && bad.stderr.contains("could not compile `std`"), "{}", bad.stderr);
}

#[test]
fn incr2c_retire_type_side_runs_under_memstat_and_std_miss_skipped_on_warm_fast_std() {
    if !incr2b_parent() { return; }
    let app = |n| format!("pub fn top() -> u32 {{ {n} }}");
    let ws = Incr2b::new("incr2c-std-retire", "pub fn mid() {}", &app(0), "pub fn dep() {}");
    let retired = "type-side query values";
    let cold = ws.check(&[]);
    assert!(cold.code == 0 && !cold.std_hit() && cold.stderr.contains(retired), "{}", cold.stderr);
    ws.write("ws/app/lib.rs", &app(1));
    let warm = ws.check(&[]);
    assert!(warm.code == 0 && warm.std_hit() && !warm.stderr.contains(retired), "{}", warm.stderr);
    // Memory accounting is fixed at the first allocation. Seed a verdict in that environment.
    let mem = [("RELAX_MEM_REPORT", "1")];
    ws.write("ws/app/lib.rs", &app(2));
    assert_eq!(ws.check(&mem).code, 0);
    ws.write("ws/app/lib.rs", &app(3));
    let measured = ws.check(&mem);
    assert!(measured.code == 0 && measured.std_hit(), "{}", measured.stderr);
    let released = measured.stderr.find(retired).expect(&measured.stderr);
    let complete = measured.stderr.find("relax mem: check complete").expect(&measured.stderr);
    assert!(released < complete, "type-side retirement precedes the retained-heap report");
}

#[test]
fn root_only_check_restores_collected_prefix_and_catches_dependency_edits() {
    if !incr2b_parent() { return; }
    let app = |n| format!("pub fn top() -> u32 {{ mid::value() + {n} }}\n");
    let ws = Incr2b::new("root-only-restore", "pub fn value() -> u32 { 3 }\n", &app(1), "pub fn dep() {}\n");
    let cold = ws.check(&[(APP_ROOT_ONLY, "1")]);
    assert_eq!(cold.code, 0, "{}", cold.stderr);
    ws.write("ws/app/lib.rs", &app(2));
    let warm = ws.check(&[(APP_ROOT_ONLY, "1")]);
    assert_eq!(warm.code, 0, "{}", warm.stderr);
    let (kept, all, last) = warm.prefix().expect(&warm.stderr);
    assert_eq!((all - kept, last), (1, "app_pkg"), "root-only check restores dependencies including mid: {}", warm.stderr);
    // An edit in `mid` still invalidates the prefix and surfaces in the root crate.
    ws.write("ws/mid/lib.rs", "pub fn value() -> &'static str { \"wrong\" }\n");
    let broken = ws.check(&[(APP_ROOT_ONLY, "1")]);
    assert_ne!(broken.code, 0, "dependency signature break must fail root-only check: {}", broken.stderr);
}

#[test]
fn warm_check_reuses_cached_constant_initializers_and_respects_verify() {
    if !incr2b_parent() { return; }
    let mid = |n| format!("pub const fn compute() -> u64 {{ {n} }}\n");
    let app = "#[pm::same]\npub static TOTAL: u64 = mid::compute();\npub const DOUBLE: u64 = mid::compute() * 2;\n";
    let ws = Incr2b::new("check-const-cache", &mid(41), app, "pub fn dep() {}\n").with_pm();
    let evaluated = |r: &Incr2bRun| -> usize {
        r.stderr.lines().find_map(|l| {
            let rest = l.strip_prefix("relax check: constant initializers: ")?;
            rest.split_whitespace().next()?.parse().ok()
        }).unwrap_or_else(|| panic!("missing constant initializers line:\n{}", r.stderr))
    };
    let cold = ws.check(&[]);
    assert_eq!(cold.code, 0, "{}", cold.stderr);
    let cold_n = evaluated(&cold);
    assert!(cold_n >= 2, "cold check must evaluate statics and consts ({cold_n}): {}", cold.stderr);
    let warm = ws.check(&[]);
    assert_eq!(warm.code, 0, "{}", warm.stderr);
    assert_eq!(evaluated(&warm), 0, "warm check must reuse cached constant values: {}", warm.stderr);
    let verify = ws.check(&[("RELAX_CACHE", "verify")]);
    assert_eq!(verify.code, 0, "{}", verify.stderr);
    assert_eq!(evaluated(&verify), cold_n, "verify mode must evaluate constants freshly: {}", verify.stderr);
    // Changing the dependency const fn must invalidate the cached constant and surface a const error.
    ws.write("ws/mid/lib.rs", "pub const fn compute() -> u64 { 1 / 0 }\n");
    let broken = ws.check(&[]);
    assert_ne!(broken.code, 0, "const evaluation failure must not reuse stale cache: {}", broken.stderr);
}
