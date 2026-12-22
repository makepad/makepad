#!/usr/bin/env python3
"""A slot installed from the disk cache's prelinked startup image is replaced by a hot reload, and
its caller -- also prelinked, not edited -- calls the new code.

usage: run.py --makepad <makepad binary>   (RELAX_STD in the environment)

Copies pkg/ to a temporary dir with a fresh disk cache; every run is a live session (`makepad run` of a working tree):
  1. fill: run once (PRELINK_ONCE=1): the cold run records the startup manifest and its image
  2. warm: run once again: the start is prelinked (verbose "prelinked N startup slots")
  3. live: run, and while it prints "out tick <n> 11" (caller = value() * 10 + 1, value() = 1):
     a. edit value() to return 2   -> the caller prints 21, stderr "patched"
     b. edit value() to return 999 -> the caller prints 9991, the program exits
     The cache trace (RELAX_CACHE_TRACE) must show value() and caller() as prelinked in run 3.
The prelinked image is the legacy stores' (RELAX_POOL_BACKEND=v1, the default here). With
RELAX_POOL_BACKEND=v2 the steps are the same on a start from the pool, without the prelink lines.
Each step waits up to 20 s. Prints PASS/FAIL per step; exit 1 on any FAIL.
"""
import os, shutil, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
relax = os.path.abspath(sys.argv[sys.argv.index("--makepad") + 1])
tmp = tempfile.mkdtemp(prefix="prelink-reload-")
pkg = os.path.join(tmp, "pkg")
shutil.copytree(os.path.join(HERE, "pkg"), pkg)
helper = os.path.join(pkg, "src", "helper.rs")
base = open(helper).read()
# the live driver writes this file once it watches the sources (RELAX_LIVE_READY)
ready = os.path.join(tmp, "live-ready")
PRELINK = os.environ.setdefault("RELAX_POOL_BACKEND", "v1") == "v1"
env = dict(os.environ, RELAX_LIVE_READY=ready, RELAX_CACHE_DIR=os.path.join(tmp, "cache"))
for k in ("RELAX_CACHE", "RELAX_PRELINK"):
    env.pop(k, None)
cmd = [relax, "run", "--verbose", "cache-prelink-reload"]

fails = 0
def step(name, ok):
    global fails
    print("%s %s" % ("PASS" if ok else "FAIL", name))
    if not ok:
        fails += 1

def once(tag):
    p = subprocess.run(cmd, cwd=pkg, env=dict(env, PRELINK_ONCE="1"), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=600)
    open(os.path.join(tmp, tag + ".log"), "w").write(p.stdout + p.stderr)
    return p

p1 = once("fill")
step("fill run prints the result", p1.returncode == 0 and "out tick 0 11" in p1.stdout)
p2 = once("warm")
step("warm run prelinks its start" if PRELINK else "warm run prints the result",
     p2.returncode == 0 and "out tick 0 11" in p2.stdout and (not PRELINK or "prelinked" in p2.stderr))

trace = os.path.join(tmp, "live.trace")
if os.path.exists(ready):
    os.remove(ready)  # written by the runs before this one
p = subprocess.Popen(cmd, cwd=pkg, env=dict(env, RELAX_CACHE_TRACE=trace), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
out, err = [], []
def pump(f, acc):
    for line in f:
        acc.append(line.rstrip("\n"))
threading.Thread(target=pump, args=(p.stdout, out), daemon=True).start()
threading.Thread(target=pump, args=(p.stderr, err), daemon=True).start()

def wait(pred, secs=20):
    t = time.time()
    while time.time() - t < secs:
        if pred():
            return True
        time.sleep(0.05)
    return False

def last_value():
    for l in reversed(out):
        if l.startswith("out tick "):
            return int(l.split()[3])
    return None

def save(text):
    # a new mtime even within the same second: write, then bump the time
    with open(helper, "w") as f:
        f.write(text)
    st = os.stat(helper)
    os.utime(helper, ns=(st.st_atime_ns, st.st_mtime_ns + 1_000_000))

# (the readiness file and the prelink report come from different threads: wait for both)
step("live run starts prelinked" if PRELINK else "live run starts", wait(lambda: last_value() == 11 and os.path.exists(ready), 120)
     and (not PRELINK or wait(lambda: any("prelinked" in l for l in err))))
save(base.replace("    1\n", "    2\n"))
ok = wait(lambda: last_value() == 21)
step("edit of the prelinked value(): the prelinked caller calls the new code", ok and any("patched" in l for l in err))
save(base.replace("    1\n", "    999\n"))
ok = wait(lambda: p.poll() is not None)
step("second edit applies, program exits", ok and last_value() == 9991 and p.returncode == 0)
if p.poll() is None:
    p.kill()
    p.wait()

prelinked = set()
try:
    for line in open(trace, errors="replace"):
        f = line.rstrip("\n").split("\t")
        if len(f) >= 6 and f[1] == "prelink":
            prelinked.add(f[5])
except FileNotFoundError:
    pass
named = lambda n: any(s == n or s.endswith("::" + n) for s in prelinked)
if PRELINK:
    step("value() and caller() came from the startup image (%d prelinked slots traced)" % len(prelinked), named("value") and named("caller"))
if fails:
    print("---- stderr"); print("\n".join(err[-40:]))
    print("---- kept", tmp)
else:
    shutil.rmtree(tmp, ignore_errors=True)
print("cache prelink reload: %d fail" % fails)
sys.exit(1 if fails else 0)
