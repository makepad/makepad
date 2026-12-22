#!/usr/bin/env python3
"""Layout and Drop edits of a precompiled app: bodies that only infer, project or inline the edited
type, and so name it in no key and no kept call, are rebuilt with it.

usage: precompiled.py <makepad binary>   (RELAX_STD in the environment)

Precompiles the app below, runs it live, and edits model.rs: `Item` grows and shrinks, then (a new
run) gets a `Drop` impl and loses it. Each edit must be patched, and the running program print the
line a fresh run of the new text prints. Exit 1 on any miss.
"""
import os, re, subprocess, sys, tempfile, threading, time
from pathlib import Path

MAIN = '''mod model;
use std::mem::{needs_drop, size_of};
use std::sync::atomic::{AtomicU64, Ordering};
pub static DROPS: AtomicU64 = AtomicU64::new(0);
pub trait Source { type Item; fn items(&self) -> Vec<Self::Item>; fn value(x: &Self::Item) -> u64; }
pub struct Three;
impl Source for Three {
    type Item = model::Item;
    fn items(&self) -> Vec<model::Item> { model::make(3) }
    fn value(x: &model::Item) -> u64 { model::value(x) }
}
pub struct Keep<S: Source> { pub x: [S::Item; 2] }
#[inline(never)]
fn inferred() -> u64 {
    let mut v = model::make(4);
    drop(v.pop());
    let mut n = 0;
    for x in v.iter() { n = n * 10 + model::value(x); }
    n
}
#[inline(never)]
fn through<S: Source>(s: &S) -> u64 {
    let mut v = s.items();
    let last = v.pop();
    let mut n = 0;
    for x in &v { n = n * 10 + S::value(x); }
    n * 10 + last.as_ref().map_or(0, |x| S::value(x))
}
#[inline(never)] fn facts<S: Source>(_: &S) -> u64 { size_of::<S::Item>() as u64 * 10 + needs_drop::<S::Item>() as u64 }
#[inline(never)] fn kept<S: Source>(_: &S) -> u64 { size_of::<Keep<S>>() as u64 }
fn folded<S: Source>(_: &S) -> u64 { size_of::<S::Item>() as u64 }
#[inline(never)] fn nested(s: &Three) -> u64 { folded(s) }
#[inline(never)] fn lent<'a>(_: &'a u64, v: <&'a [u64] as IntoIterator>::IntoIter) -> u64 { v.sum() }
#[inline(never)] fn toss() { drop(model::one()); }
#[inline(never)] fn leave() { let _x = model::one(); }
// (a host that handles none itself, of copies that do)
fn sized() -> u64 { size_of::<model::Item>() as u64 }
fn spared() { drop(model::one()); }
#[inline(never)] fn host() -> u64 { sized() + 1 }
#[inline(never)] fn drop_host() { spared(); }
#[inline(never)] fn drops() -> u64 { DROPS.swap(0, Ordering::SeqCst) }
fn tick(n: u64) {
    let (a, b) = (inferred(), through(&Three));
    let vecs = drops();
    toss();
    let tossed = drops();
    leave();
    let left = drops();
    drop_host();
    let hosted = drops();
    let a = a + lent(&a, [0u64][..].into_iter());
    println!("out {n} {a} {b} size {} {} {} {} drops {vecs} {tossed} {left} {hosted}", facts(&Three), kept(&Three), nested(&Three), host());
}
fn main() {
    // (a thread per tick: no frame of an edited fn stays)
    for n in 0.. {
        std::thread::spawn(move || tick(n)).join().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
'''

def model(fields="pub a: u64", make="Item { a }", extra=""):
    return f'''pub struct Item {{ {fields} }}
{extra}
#[inline(never)] pub fn make(n: u64) -> Vec<Item> {{ (1..n + 1).map(|a| {make}).collect() }}
#[inline(never)] pub fn one() -> Item {{ let a = 1; {make} }}
#[inline(never)] pub fn value(x: &Item) -> u64 {{ x.a }}
'''

DROP = "impl Drop for Item { fn drop(&mut self) { crate::DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst); } }"
SMALL, PLAIN = model(), "123 123 size 80 16 8 9 drops 0 0 0 0"
RUNS = {
    "layout": [(model("pub pad: [u64; 3], pub a: u64", "Item { pad: [a + 50; 3], a }"), "123 123 size 320 64 32 33 drops 0 0 0 0"), (SMALL, PLAIN)],
    "drop": [(model(extra=DROP), "123 123 size 81 16 8 9 drops 7 1 1 1"), (SMALL, PLAIN)],
}

binary = str(Path(sys.argv[1]).resolve())
failed = []
with tempfile.TemporaryDirectory(prefix="relax-precompiled-") as tmp:
    root = Path(tmp).resolve()
    app, ready = root / "app", root / "live-ready"
    (app / "src").mkdir(parents=True)
    (app / "Cargo.toml").write_text('[package]\nname = "precompiled-edit"\nversion = "0.0.0"\nedition = "2021"\n[workspace]\n')
    (app / "src/main.rs").write_text(MAIN)
    src = app / "src/model.rs"
    env = dict(os.environ, RELAX_LIVE_READY=str(ready), RELAX_MEM_REPORT="1")
    for name in ("cache", "home", "target"):
        (root / name).mkdir(mode=0o700)
        env["RELAX_%s_DIR" % name.upper() if name != "home" else "RELAX_HOME"] = str(root / name)
    for key in ("RELAX_POOL_BACKEND", "RELAX_CACHE"):
        env.pop(key, None)

    def save(text):
        # a new mtime even within the same tick of the clock
        src.write_text(text)
        st = src.stat()
        os.utime(src, ns=(st.st_atime_ns, st.st_mtime_ns + 1_000_000))

    for name, edits in RUNS.items():
        save(SMALL)
        ready.unlink(missing_ok=True)
        pre = subprocess.run([binary, "precompile", "--ahead", "precompiled-edit"], cwd=app, env=env, capture_output=True, text=True)
        if pre.returncode:
            sys.exit(pre.stdout + pre.stderr)
        p = subprocess.Popen([binary, "run", "--ahead", "--verbose", "precompiled-edit"], cwd=app, env=env,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, errors="replace")
        out, err = [], []
        pumps = [threading.Thread(target=lambda f=f, to=to: to.extend(f), daemon=True) for f, to in ((p.stdout, out), (p.stderr, err))]
        for t in pumps:
            t.start()

        def wait(ok, secs):
            end = time.monotonic() + secs
            while time.monotonic() < end and p.poll() is None and not ok():
                time.sleep(0.05)
            return ok()

        def shown(want):
            line = next((l for l in reversed(out) if l.startswith("out ")), "")
            return line.split(" ", 2)[2:] == [want + "\n"]

        def step(what, ok):
            print("%s %s" % ("PASS" if ok else "FAIL", what), flush=True)
            if not ok:
                failed.append(what)
                print("".join(out[-2:] + [l for l in err if not l.startswith("relax mem")][-20:]), flush=True)

        try:
            # (it takes edits once it has pinned the sources it was built from)
            step(f"{name}: runs precompiled", wait(lambda: shown(PLAIN) and ready.exists() and any("pool source pins:" in l for l in err), 120))
            for k, (text, want) in enumerate(edits):
                at = len(err)
                save(text)
                step(f"{name}: edit {k + 1}", wait(lambda: shown(want) and any("patched" in l for l in err[at:]), 60))
        finally:
            if p.poll() is None:
                p.kill()
            p.wait()
            for t in pumps:
                t.join()
sys.exit(1 if failed else 0)
