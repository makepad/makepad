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
    let mut reuse = std::env::var_os("RELAX_CHECK_REUSE_STORE").map(|s| crate::check_reuse::Reuse::open_in(&prog, root, &crates, std::path::Path::new(&s), mode));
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
    std::fs::write(dir.join("lib.rs"), lib.replace("pub fn f() -> u32 { 1 }", "pub fn f() -> u32 {\n    2\n}")).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &[], "a body edit");
    assert_eq!((reused.hits, reused.replayed, cold.verified), (1, 3, 5), "a body edit: {reused:?}, {cold:?}");
    std::fs::write(dir.join("lib.rs"), lib.replace("#[allow(unused_variables)]\n", "")).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &[], "a parent module's attribute removed");
    assert_eq!((reused.hits, reused.replayed, cold.verified), (1, 0, 3), "a parent module's attribute removed: {reused:?}, {cold:?}");
    std::fs::remove_dir_all(&dir).unwrap();
    let uses = format!("use std::io::Cursor;\nuse std::sync::*;\n{LIB}pub fn cur_a() -> u64 {{ Cursor::new(Arc::new(1u8)).position() }}\n\
        pub fn cur_b() -> u64 {{ Cursor::new(Arc::new(2u8)).position() }}\n");
    let one = [("RELAX_JOBS", "1")];
    let dir = package("body-uses", &[("lib.rs", &uses), ("bin.rs", BIN)]);
    let first = check_in_child(&dir, true, &one);
    assert_eq!((first.hits, first.code), (0, 0), "{first:?}");
    std::fs::write(dir.join("lib.rs"), uses.replace("Cursor::new(Arc::new(1u8)).position()", "0")).unwrap();
    let (reused, cold) = reused_and_verified(&dir, &one, "the body that looked up an import first edited");
    // replayed: f, unused_in_lib, cur_b; verified: those, cur_a's new verdict, the binary's unused_in_bin
    assert_eq!((reused.hits, reused.replayed, cold.verified), (1, 3, 5), "the body that looked up an import first edited: {reused:?}, {cold:?}");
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
    let bin = format!("{bin}pub fn g() {{}}\n");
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
    // check stored, and the binary's unused_in_bin (main's facts have a position)
    assert_eq!((reused.hits, reused.replayed, cold.verified), (1, 2, 4), "a body edit beside an include!: {reused:?}, {cold:?}");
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
    let other = [("RELAX_JOBS", "3"), ("RELAX_RUN_OWNER", "L2"), ("RELAX_CHECK_GROUP", "4242")];
    let (reused, _) = reused_and_verified(&dir, &other, "another owner and job count");
    assert!(reused.full && reused.hits == 2, "a store one owner and job count filled serves another: {reused:?}");
    let unknown = check_in_child(&dir, true, &[other[0], other[1], other[2], ("RELAX_CHECK_KEY_PROBE", "1")]);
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
fn an_edit_keeping_size_and_mtime_gets_a_fresh_verdict() {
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
    // the cold check stored every verdict: its output is the early record
    let early = check();
    assert!(early.0 == Some(0) && early.1 == cold.1 && early.2, "the early record is printed: {}", early.3);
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
const TARGET_CHILD: &str = "RELAX_CHECK_TARGET_CHILD";

/// In a child (APP_CHILD names the workspace folder): `makepad check app_pkg` there, as the command
/// line runs it (verbose: the type counts of the image it records and restores): the checked crates
/// load again, the crates below them come from the collected image.
#[test]
fn app_check_child() {
    let Some(dir) = std::env::var_os(APP_CHILD).map(std::path::PathBuf::from) else { return };
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    std::env::set_current_dir(&dir).unwrap();
    let sess = std::sync::Arc::new(crate::Session::default());
    let mut args = vec!["--verbose".to_string(), "--check".to_string()];
    if std::env::var_os(APP_WORKSPACE).is_some() { args.push("--workspace".to_string()); }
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
    fn check_of(&self, workspace: bool) -> (i32, String) {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        if workspace { command.env(APP_WORKSPACE, "1"); } else { command.env_remove(APP_WORKSPACE); }
        let out = crate::test_child::output(command
            .args(["--exact", "check_reuse_tests::app_check_child", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(APP_CHILD, self.0.join("ws")).env("RELAX_CACHE_DIR", self.0.join("cache"))
            .env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_WORKSPACE").env_remove("RELAX_CACHE").env_remove("RELAX_CHECK_EAGER"));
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
/// again, and the error each brings is reported.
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
        // (with an edit of the app's too: no body verdict of the old interface stands)
        ws.write("ws/app/lib.rs", &app(3));
        let r = ws.check();
        assert!(r.0 != 0 && r.1.contains(code) && replayed_bodies(&r.1) == 0, "{what}, with an app edit: {}", r.1);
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
