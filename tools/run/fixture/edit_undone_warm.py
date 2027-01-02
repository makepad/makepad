#!/usr/bin/env python3
"""A live edit that leaves the boot text leaves no crate edited, and the next start is warm.

usage: edit_undone_warm.py [--only none,refused,undone]
  (run from the workspace root; the JIT runs through `cargo run --profile host`; RELAX_STD
   defaults to libs/relax/compiler/std)

Each case copies live_kinds/ to a fresh dir with its own RELAX_HOME and runs
`makepad run --verbose --ahead=minimal relax-live-kinds` (no window: a program that never presents)
twice, hidden and muted. The first run boots cold; once its collected program is recorded it
gets the case's edits, then it ends (its exit write runs):
  none   : no edit (the baseline of the second run's cache use);
  refused: an edit with a type error is refused, and the text is put back;
  undone : an edit is patched, then undone (the boot text again).
What each check proves (red = which fails without which change):
  - "recorded while it ran" (every case): a program that never presents records its collected
    program soon after its startup goes quiet, as an app does after its first present, not only
    at its exit (red without the headless record: then it is recorded at the exit, which an edit
    before it stops, so the next start collects again);
  - "the mark clears" (refused, undone): the edit leaves no crate edited ("relax live: not
    edited"), so the rest of the run records and checks as an unedited run does (red without the
    marks fix: a refused edit, or one that puts the boot text back, left its crate edited);
  - "code / borrowck / keys from the cache" (refused, undone): the second run takes the crate's
    code (cache misses), borrow-check verdicts (gandalf's fns checked) and startup keys (manifest
    slots without cached code) from the cache as the baseline's second run does. These pass
    without either change too: they hold the guards on an edit's leftover versions (no collected
    program captured, no verdict stored, from tables that hold them) to costing the next start
    nothing;
  - "restored": the second run restores the collected program the first run recorded before the
    edit: the edit and the exit's writes leave it in place. The first run's edits wait for that
    record (an edited run records none: its tables hold the edit's versions); a record that lands
    more than EDIT_UNDONE_RECORD_WAIT s after the run is up fails the case as "the record took N s".
Prints `edit_undone_warm: ok` or `edit_undone_warm: FAIL ...`; exit 1 on failure.
Every run traces its cache lookups (RELAX_CACHE_TRACE, per run in the case's folder); a case whose
second run misses names the fns it missed and what its first run did not record. EDIT_UNDONE_TRACE=1
also prints each run's cache, collection and live lines and those lookups.
"""
import json, os, re, shutil, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
PKG = os.path.join(HERE, "live_kinds")
ROOT = os.path.abspath(os.path.join(HERE, "../../.."))
JIT = ["cargo", "run", "--profile", "host", "-q", "--manifest-path", os.path.join(ROOT, "Cargo.toml"), "-p", "makepad-run", "--bin", "makepad", "--"]
os.environ.setdefault("RELAX_STD", os.path.join(ROOT, "libs/relax/compiler/std"))
WAIT = float(os.environ.get("EDIT_UNDONE_WAIT", "300"))
RECORD_WAIT = float(os.environ.get("EDIT_UNDONE_RECORD_WAIT", "10"))
# (the record lands about 2 s after the start, the edits take about 3 s more)
RUN_SECS = 20
K = "src/kinds.rs"
BODY = ("pub fn body() -> u64 { 1 }", "pub fn body() -> u64 { 2 }")
BAD = ("pub fn mfile_val() -> u64 { 0 }", "pub fn mfile_val() -> u64 { (|x: u64| x)(0) + \"x\" }")
BROKE = ("panicked", "internal compiler error", "FATAL", "the watcher stopped")
RECORDED = "relax collected: recorded "


def copy_pkg(dst):
    shutil.copytree(PKG, dst)
    # the copy is a workspace of its own: this checkout's widgets and [patch.crates-io] (live_kinds.py)
    manifest = os.path.join(dst, "Cargo.toml")
    text = open(manifest).read().replace('"../../../../widgets"', json.dumps(os.path.relpath(os.path.join(ROOT, "widgets"), dst)))
    patch, on = [], False
    for line in open(os.path.join(ROOT, "Cargo.toml")):
        if line.startswith("["):
            on = line.strip() == "[patch.crates-io]"
        elif on and 'path = "' in line:
            crate, rest = line.split("=", 1)
            path = rest.split('path = "', 1)[1].split('"', 1)[0]
            patch.append("%s = { path = %s }" % (crate.strip(), json.dumps(os.path.relpath(os.path.join(ROOT, path), dst))))
    open(manifest, "w").write(text + "\n[patch.crates-io]\n" + "\n".join(patch) + "\n")


def edit(pkg, old, new):
    p = os.path.join(pkg, K)
    s = open(p).read()
    assert s.count(old) == 1, "%r is in %s %d times" % (old, K, s.count(old))
    open(p, "w").write(s.replace(old, new))


class Run:
    """One run of the fixture: its stderr lines with their arrival times, and its probe lines."""
    def __init__(self, work, home, pkg, secs, tag):
        self.err, self.out = [], []
        self.ready = os.path.join(work, "ready")
        if os.path.exists(self.ready):
            os.remove(self.ready)
        # (the legacy store holds the collected program and the verdicts this checks)
        env = dict(os.environ, RELAX_LIVE_READY=self.ready, RELAX_HOME=home, RELAX_CACHE_DIR=os.path.join(home, "cache"),
                   RELAX_TARGET_DIR=os.path.join(home, "target"), MAKEPAD_HIDE_WINDOWS="1", MAKEPAD_MUTE="1",
                   LIVE_KINDS_SECS=str(secs), RELAX_LIVE_TRACE="1", RELAX_BOOT_TRACE="1", MAKEPAD_REMOTE="1",
                   RELAX_POOL_BACKEND="v1", RELAX_O3="0")
        # traced: each lookup of the cache, so a miss names its fn (cache.rs trace_keyed; kept in
        # memory, written at the exit)
        self.trace = os.path.join(work, "cache-trace-%s" % tag)
        env["RELAX_CACHE_TRACE"] = self.trace
        self.p = subprocess.Popen(JIT + ["run", "--quiet", "--verbose", "--ahead=minimal", "relax-live-kinds"], cwd=pkg, env=env,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, errors="replace", start_new_session=True)
        threading.Thread(target=self.pump, args=(self.p.stdout, self.out), daemon=True).start()
        threading.Thread(target=self.pump, args=(self.p.stderr, self.err), daemon=True).start()

    @staticmethod
    def pump(f, acc):
        for line in f:
            acc.append((time.time(), line.rstrip("\n")))

    def lines(self, since=0):
        return [l for _, l in self.err[since:]]

    def has(self, s, since=0):
        return any(s in l for l in self.lines(since))

    def at(self, s):
        return next((t for t, l in self.err if s in l), None)

    def wait(self, pred, secs):
        t = time.time()
        while time.time() - t < secs:
            if pred():
                return True
            if self.p.poll() is not None:
                return pred()
            time.sleep(0.05)
        return False

    def up(self):
        ticks = lambda: sum(1 for _, l in self.out if l.startswith("out "))
        return self.wait(lambda: os.path.exists(self.ready) and ticks() >= 3 and self.has("watcher gate open"), WAIT)

    def live(self, pkg, old, new, verdict):
        """Saves an edit and waits for the JIT's verdict line on it ("NOT applied", ": patched (")."""
        n = len(self.err)
        edit(pkg, old, new)
        ok = self.wait(lambda: self.has(verdict, n), WAIT)
        time.sleep(1)
        return ok

    def end(self):
        try:
            self.p.wait(timeout=WAIT)
        except subprocess.TimeoutExpired:
            self.p.kill()
            self.p.wait()
            return "the run did not end"
        return next(("broke: " + l.strip()[:200] for l in self.lines() if any(b in l for b in BROKE)), None)

    def missed(self):
        """The cache lookups of this run that missed, and what it did not record and why."""
        if not os.path.exists(self.trace):
            return []
        lines = [l.rstrip("\n") for l in open(self.trace, errors="replace")]
        return [l for l in lines if "\tmiss" in l or ("\tnorecord" in l and "norecord:exists" not in l)]

    def stats(self):
        """(cache misses, gandalf fns checked, manifest slots without cached code); None: not printed."""
        def num(pattern):
            m = next((re.search(pattern, l) for l in self.lines() if re.search(pattern, l)), None)
            return int(m.group(1)) if m else None
        return (num(r"relax cache: \d+ hits, (\d+) misses"), num(r"gandalf: (\d+) fns checked"),
                num(r"startup manifest of \d+ slots \(\d+ before the first present, (\d+) without cached code\)"))


def show(tag, r):
    if os.environ.get("EDIT_UNDONE_TRACE"):
        for l in r.lines():
            if "relax collected:" in l or "relax cache: " in l and " hits, " in l or l.startswith("gandalf: ") \
                    or "startup manifest of" in l or ("relax live:" in l and "watch round" not in l and "rewatch" not in l):
                print("  %s | %s" % (tag, l[:220]), flush=True)
        print("  %s | stats (misses, checked, uncached manifest slots): %s" % (tag, r.stats()), flush=True)
        for l in r.missed()[:20]:
            print("  %s | cache %s" % (tag, l[:220]), flush=True)


def case(root, name, base):
    """The case's failures, in the order they matter (empty: it passed), and its second run's stats."""
    work = os.path.join(root, name)
    pkg, home = os.path.join(work, "pkg"), os.path.join(work, "home")
    os.makedirs(work)
    copy_pkg(pkg)
    r = Run(work, home, pkg, RUN_SECS, "1")
    if not r.up():
        r.p.kill()
        return ["first run: not up: %s" % (r.lines()[-1][:160] if r.err else "")], None
    t_up = time.time()
    # the edits wait for the record: an edited run records none (its tables hold the edit's versions)
    if not r.wait(lambda: r.has(RECORDED), WAIT):
        r.p.kill()
        r.p.wait()
        return ["first run: the collected program was not recorded while it ran (not before its edits)"], None
    fails = []
    took = max(0.0, r.at(RECORDED) - t_up)
    if took > RECORD_WAIT:
        fails.append("first run: the record took %.1f s after the run was up (EDIT_UNDONE_RECORD_WAIT %.0f s)" % (took, RECORD_WAIT))
    steps = {"none": [], "refused": [(BAD, "NOT applied", "the type error was not refused"), ((BAD[1], BAD[0]), ": patched (", "putting the text back was not patched")],
             "undone": [(BODY, ": patched (", "the edit was not patched"), ((BODY[1], BODY[0]), ": patched (", "the undo was not patched")]}[name]
    for (old, new), verdict, why in steps:
        if not r.live(pkg, old, new, verdict):
            r.p.kill()
            return fails + [why], None
    if name != "none" and not r.has("relax live: not edited"):
        fails.append("the mark did not clear: the crate stayed edited")
    broke = r.end()
    # (the main loop's last tick: the record must come before it, not in the exit write)
    t_end = r.out[-1][0] if r.out else 0
    show(name + " 1", r)
    if broke:
        return fails + ["first run: " + broke], None
    t_rec = r.at(RECORDED)
    if t_rec is None or t_rec > t_end:
        fails.append("first run: the collected program was not recorded while it ran (%s)" % ("at its exit" if t_rec else "not at all"))
    r2 = Run(work, home, pkg, 4, "2")
    r2.up()
    broke = r2.end()
    show(name + " 2", r2)
    if broke:
        fails.append("second run: " + broke)
    got = r2.stats()
    if base is not None:
        for what, b, g in zip(("code (cache misses)", "borrowck (fns checked)", "keys (manifest slots without cached code)"), base, got):
            if g is None or b is None:
                fails.append("second run: no %s count" % what)
            elif g > b:
                fails.append("second run: %s %d, the unedited baseline's %d" % (what, g, b))
    if got and base and got[0] is not None and base[0] is not None and got[0] > base[0]:
        # which fns: the second run's misses, and what the first run did not record
        # (time, what, thread, crate, fn, stable name, code key, identity)
        for tag, run in (("second run", r2), ("first run", r)):
            for l in run.missed()[:12]:
                print("%s: %s cache %s" % (name, tag, l[:240]), flush=True)
    if not r2.has("relax collected: restored "):
        why = [l for l in r2.lines() if "relax collected: not restored" in l or "relax collected: prefix" in l]
        fails.append("second run: the collected program was not restored (%s)" % (why[0].strip()[:160] if why else "no restore line"))
    return fails, got


args = sys.argv[1:]
only = [c for c in (args[args.index("--only") + 1] if "--only" in args else "").split(",") if c]
os.makedirs(os.path.join(ROOT, "target"), exist_ok=True)
root = tempfile.mkdtemp(prefix="edit-undone-", dir=os.path.join(ROOT, "target"))
fails = []
base = None
for name in ["none", "refused", "undone"]:
    if only and name not in only and name != "none":
        continue
    why, got = case(root, name, base)
    if name == "none":
        base = got
    print("%s: %s" % (name, "; ".join(why) or "ok"), flush=True)
    if why:
        fails.append("%s: %s" % (name, "; ".join(why)))
if fails:
    print("edit_undone_warm: FAIL %s (runs in %s)" % (" | ".join(fails), root))
    sys.exit(1)
shutil.rmtree(root)
print("edit_undone_warm: ok")
