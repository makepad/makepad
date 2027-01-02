#!/usr/bin/env python3
"""Collect the Relax developer benchmark scorecard. Python 3 standard library only."""
import argparse
import contextlib
import json
import math
import os
from pathlib import Path
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[3]
REPRESENTATIVE = ("f32_simd", "match_tokens", "shape", "sparse_lu_newton", "sdf_dual_contour", "ui_draw_batch")
# Each anchor identifies a real, non-test body in the package or a direct dependency.
WIDGET_LEAF = ("widgets/core/src/widget.rs", "pub fn is_empty(&mut self) -> bool {")
CHECKS = {
    "makepad-widgets-core": (WIDGET_LEAF, ("libs/tween/src/engine.rs", "pub fn defaults(&self) -> TweenOpts {")),
    "makepad-app-wm": (("apps/wm/src/module_host.rs", "pub fn is_module(&self, client: ClientId) -> bool {"),
                       ("libs/strict_json/src/lib.rs", "pub fn is_null(&self) -> bool {")),
    "relax-compiler": (("libs/relax/compiler/src/lib.rs", "fn count_lines(s: &[u8]) -> usize {"),
                       ("libs/relax/session/src/options.rs", "pub fn is_grant_word(word: &str) -> bool {")),
}


class YieldRequested(Exception):
    pass


def checkpoint():
    path = os.environ.get("DEVHUB_YIELD")
    if path and Path(path).exists():
        raise YieldRequested()


def output(args, cwd=ROOT, env=None):
    checkpoint()
    return subprocess.check_output(args, cwd=cwd, text=True, env=env)


def cpu_model():
    if sys.platform == "darwin":
        return output(["sysctl", "-n", "machdep.cpu.brand_string"]).strip()
    if Path("/proc/cpuinfo").exists():
        info = Path("/proc/cpuinfo").read_text()
        match = re.search(r"^(?:model name|Hardware)\s*:\s*(.+)$", info, re.M)
        if match:
            return match[1]
    return platform.machine()


def binary(cwd, name, env):
    metadata = json.loads(output(["cargo", "metadata", "--offline", "--no-deps", "--format-version=1"], cwd, env))
    return Path(metadata["target_directory"]) / "release" / name


def time_metrics(log, elapsed):
    metrics = {"wall_ms": elapsed * 1000}
    def read(key, pattern, scale=1):
        found = re.search(pattern, log, re.M)
        if found:
            metrics[key] = float(found[1]) * scale
    if sys.platform == "darwin":
        read("user_s", r"([\d.]+) user\b")
        read("sys_s", r"([\d.]+) sys\b")
        read("peak_rss_mib", r"^\s*(\d+)\s+maximum resident set size", 1 / 2**20)
        read("phys_footprint_mib", r"^\s*(\d+)\s+peak memory footprint", 1 / 2**20)
    else:
        read("user_s", r"User time \(seconds\): ([\d.]+)")
        read("sys_s", r"System time \(seconds\): ([\d.]+)")
        read("peak_rss_mib", r"Maximum resident set size \(kbytes\): (\d+)", 1 / 1024)
    if "user_s" in metrics and "sys_s" in metrics:
        metrics["cpu_util_pct"] = (metrics["user_s"] + metrics["sys_s"]) / elapsed * 100
    return metrics


def driver_metrics(log):
    metrics = {}
    for metric, pattern in {
        "compile_lock_wall_ms": r"compile wall ([\d.]+) ms",
        "o3_backend_cpu_ms": r"back ends ([\d.]+) ms cpu",
        "o3_builds": r"\(gone cold\), (\d+) installed",
        "o3_dropped": r"rebuild requests\), (\d+) dropped",
        "o3_retiers": r"installed \((\d+) rebuild requests\)",
        "o3_gone_cold": r"(\d+) left the queue at their pick \(gone cold\)",
        "o3_optimized_off_owner": r"(\d+) optimised off it, [\d.]+ ms cpu",
        "typeck_cpu_ms": r"cpu typeck ([\d.]+) ms",
        "lower_cpu_ms": r"cpu typeck [\d.]+ ms, lower ([\d.]+) ms",
        "opt_cpu_ms": r"cpu typeck [\d.]+ ms, lower [\d.]+ ms, opt ([\d.]+) ms",
        "codegen_cpu_ms": r"cpu typeck [\d.]+ ms, lower [\d.]+ ms, opt [\d.]+ ms, codegen ([\d.]+) ms",
    }.items():
        matches = re.findall(pattern, log)
        if matches:
            metrics[metric] = float(matches[-1])
    stats = re.findall(r"(\d+) bodies simplified, \d+ kept, (\d+) shared", log)
    if stats:
        misses, hits = map(int, stats[-1])
        metrics.update(prep_shared_hits=hits, prep_simplified=misses)
        if hits + misses:
            metrics["prep_hit_pct"] = 100 * hits / (hits + misses)
    replay = re.findall(r"body verdicts: \d+ owners, (\d+) replayed", log)
    if not replay:
        replay = re.findall(r"(\d+) of \d+ bodies replayed from stored verdicts", log)
    if replay:
        metrics["bodies_replayed"] = sum(map(int, replay))
    reused = re.search(r"(\d+)(?: of \d+)? crates unchanged since a passing check", log)
    if reused:
        metrics["crate_verdicts_reused"] = int(reused[1])
        metrics.setdefault("bodies_replayed", 0)
    for phases in re.findall(r"^relax check: body cpu s: (.*)$", log, re.M):
        for phase, seconds in re.findall(r"(typeck|borrowck) ([\d.]+)", phases):
            metrics["body_" + phase + "_cpu_ms"] = 1000 * float(seconds)
    for phase, ms in re.findall(r"^relax: (load\+parse(?: \([^\n]*?\))?|resolve|signatures(?:/layouts)?|app check)\s+([\d.]+) ms\s+\(t=", log, re.M):
        metrics[phase.split(" (")[0] + "_ms"] = float(ms)
    return metrics


def run(cmd, cwd, env, resources=False):
    checkpoint()
    args = list(map(str, cmd))
    start = time.monotonic()
    if resources and sys.platform.startswith("linux") and not Path("/usr/bin/time").is_file():
        # A drained worker can have only the shell's time builtin. Read this child's
        # high-water mark directly; RUSAGE_CHILDREN would retain earlier runs' peaks.
        with tempfile.TemporaryFile() as capture, subprocess.Popen(
            args, cwd=cwd, env=env, stdout=capture, stderr=subprocess.STDOUT
        ) as child:
            _, status, usage = os.wait4(child.pid, 0)
            child.returncode = os.waitstatus_to_exitcode(status)
            code = child.returncode
            elapsed = time.monotonic() - start
            capture.seek(0)
            log = capture.read().decode(errors="replace")
        stats = dict(wall_ms=elapsed * 1000, user_s=usage.ru_utime, sys_s=usage.ru_stime,
                     cpu_util_pct=100 * (usage.ru_utime + usage.ru_stime) / elapsed,
                     peak_rss_mib=usage.ru_maxrss / 1024)
    else:
        timer = ["/usr/bin/time", "-l" if sys.platform == "darwin" else "-v"] if resources else []
        proc = subprocess.run(timer + args, cwd=cwd, env=env, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, text=True, errors="replace")
        elapsed = time.monotonic() - start
        code, log = proc.returncode, proc.stdout
        stats = time_metrics(log, elapsed) if resources else {}
    if code:
        lines = log.splitlines()
        errors = [s for s in lines if re.search(r'error|panic|failed', s, re.I)]
        raise RuntimeError(f"{' '.join(args)} exited {code}\n" + "\n".join((errors[:6] + lines[-5:]))[:3500])
    stats.update(driver_metrics(log))
    return log, stats


def scratch_copy(dest):
    # Only source inputs, never .git, target, caches or hard links back into the checkout.
    def copy_repo(src, dst):
        files = output(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"], src)
        for index, entry in enumerate(files.split("\0")):
            if index % 256 == 0:
                checkpoint()
            if not entry:
                continue
            a, b = src / entry, dst / entry
            if a.is_symlink():
                b.parent.mkdir(parents=True, exist_ok=True)
                b.symlink_to(os.readlink(a))
            elif a.is_file():
                b.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(a, b)
            elif a.is_dir() and (a / ".git").exists():
                copy_repo(a, b)
    copy_repo(ROOT, dest)
    # These optional checkouts may be ignored by the parent repository.
    for path in ("apps/commercial", "apps/source-library"):
        if (ROOT / path / ".git").exists() and not (dest / path).exists():
            copy_repo(ROOT / path, dest / path)


@contextlib.contextmanager
def body_edit(root, anchor):
    path, signature = anchor
    file = root / path
    if root.resolve() not in file.resolve().parents or file.is_symlink():
        raise ValueError(f"edit outside scratch copy: {file}")
    original = file.read_bytes()
    old = signature.encode() + b"\n"
    if original.count(old) != 1:
        raise ValueError(f"expected one edit anchor {signature} in {path}")
    file.write_bytes(original.replace(old, old + b"        core::hint::black_box(());\n"))
    try:
        yield
    finally:
        file.write_bytes(original)


def native_code(path, package):
    """Bytes of a native binary's text section, and of the functions named after `package` in it."""
    rows = []
    for line in output(["nm", "-n", path]).splitlines():
        row = line.split(None, 2)
        if len(row) == 3 and row[1] in "tTwW":
            rows.append((int(row[0], 16), row[2]))
    own = sum(end - start for (start, fn), (end, _) in zip(rows, rows[1:]) if package in fn)
    if sys.platform == "darwin":
        found = re.search(r"Section __text: (\d+)", output(["size", "-m", path]))
    else:
        found = re.search(r"^\.text\s+(\d+)", output(["size", "-A", path]), re.M)
    if not found or not own:
        raise ValueError(f"no text section or no {package} symbols in {path}")
    return int(found[1]), own


class Suite:
    def __init__(self, args, temp, result):
        self.args, self.temp, self.result = args, temp, result
        self.env = dict(os.environ, LC_ALL="C", CARGO_NET_OFFLINE="true", MAKEPAD_MUTE="1",
                        MAKEPAD_HIDE_WINDOWS="1",
                        BENCH_FONT=str(ROOT / "widgets/resources/IBMPlexSans-Text.ttf"),
                        RELAX_STD=str(HERE.parent / "std"))
        self.env.pop("RELAX_CACHE", None)
        self.env.pop("RELAX_FN_COST", None)
        self.run_env = dict(self.env, RELAX_CACHE="off", RELAX_VERBOSE="1")
        self.scratch = None

    def setup(self):
        if os.environ.get("MAKEPAD_BIN"):
            self.jit = Path(os.environ["MAKEPAD_BIN"]).resolve(strict=True)
        else:
            run(["cargo", "build", "--release", "--offline", "-p", "makepad-run", "--bin", "makepad"], ROOT, self.env)
            self.jit = binary(ROOT, "makepad", self.env)

    def jig(self, *args):
        return [self.jit, "run", "--no-live", "--quiet", "--verbose", "relax-bench-rt", "--", *args]

    def record(self, key, metrics, **details):
        self.result["cases"][key] = dict(status="ok", metrics=metrics, **details)

    def error(self, key, error):
        self.result["cases"][key] = {"status": "failed", "error": str(error)}
        print(f"**Failed** {key}: {error}", file=sys.stderr, flush=True)

    def runtime(self):
        build_log, _ = run(["cargo", "build", "--release", "--offline"], HERE, self.env)
        self.result["native_build_warnings"] = [s for s in build_log.splitlines() if s.startswith("warning:")]
        native = binary(HERE, "relax-bench-rt", self.env)
        names = output([native, "--list"], HERE, self.env).splitlines()
        legacy = output([native, "--only-legacy", "--list"], HERE, self.env).splitlines()
        if len(set(names)) != 36 or len(set(legacy)) != 30 or names[:30] != legacy:
            raise ValueError("expected 30 distinct legacy and 6 additional kernels")
        ratios = {}
        for name in names:
            key = "runtime/" + name
            try:
                def measure(label, cmd, warm_ms):
                    env = dict(self.run_env, BENCH_WARM_MS=str(warm_ms),
                               BENCH_REPS="3" if self.args.quick else "10", RELAX_O3_TRACE="1")
                    log, _ = run(cmd, HERE, env)
                    rows = re.findall(r"^\| " + re.escape(name) + r" ([\d.]+) (\d+)$", log, re.M)
                    if len(rows) != 1 or float(rows[0][0]) <= 0:
                        raise ValueError(f"missing valid {label} measurement for {name}")
                    return rows[0], log

                warm_ms = 800 if self.args.quick else 7000
                (llvm, ref), _ = measure("LLVM", [native, name], warm_ms)
                for jit_warm_ms in ([warm_ms, 7000] if self.args.quick else [warm_ms]):
                    (relax, checksum), log = measure("Relax", self.jig(name), jit_warm_ms)
                    if ref != checksum:
                        raise ValueError(f"checksum mismatch: LLVM {ref}, Relax {checksum}")
                    installed = re.findall(r"^O3 done #\d+ .*? (\S+): installed", log, re.M)
                    kernel_o3 = any(fn.endswith("::" + name) for fn in installed)
                    if kernel_o3:
                        break
                ratio = float(relax) / float(llvm)
                self.record(key, dict(llvm_ms=float(llvm), relax_ms=float(relax), ratio=ratio),
                            checksum=checksum, kernel_o3=kernel_o3, jit_warm_ms=jit_warm_ms,
                            o3_installed_functions=sorted(set(installed)))
                ratios[name] = ratio
            except (RuntimeError, ValueError) as exc:
                self.error(key, exc)
        for label, group in [("legacy30", legacy), ("full36", names)]:
            if all(k in ratios for k in group):
                rs = [ratios[k] for k in group]
                self.record("runtime/"+label, {"geomean": math.exp(sum(map(math.log, rs))/len(rs)),
                                               "median": statistics.median(rs)})
        if len(ratios) != 36:
            raise ValueError(f"{len(ratios)}/36 checksum-verified results")

    def aot(self):
        """Precompiled O3 against rustc on programs nothing is tuned for: run speed, code size and
        compile cost. The Relax size is every body the precompile emits, std's included; rustc's is
        the text section of its binary. `own` counts the functions of the package alone. All in KiB."""
        root, name = HERE / "untuned", "relax-bench-untuned"
        cargo = dict(self.env, CARGO_TARGET_DIR=str(self.temp / "untuned"))
        run(["cargo", "build", "--release", "--offline"], root, cargo)
        native = binary(root, name, cargo)
        env = dict(self.env, RELAX_CACHE_DIR=str(self.temp / "aot"))
        _, stats = run([self.jit, "precompile", "--force", "--quiet", name, "--release", "--offline"], root, env, resources=True)
        costs = self.temp / "aot-cost"
        # The cost log slows the build it describes, so it gets a build of its own.
        run([self.jit, "precompile", "--force", "--quiet", name, "--release", "--offline"], root,
            dict(env, RELAX_CACHE_DIR=str(self.temp / "aot-size"), RELAX_FN_COST=str(costs)))
        bodies = {}
        for part in self.temp.glob("aot-cost.*"):
            for line in part.read_text(errors="replace").splitlines():
                row = line.split("\t")
                if row[0] == "fn" and row[3] == "1" and int(row[12]):
                    bodies[row[2]] = int(row[12]), row[13]
        if not bodies:
            raise ValueError("the precompile reported no emitted body")
        text, own = native_code(native, name.replace("-", "_"))
        relax_own = sum(size for size, fn in bodies.values() if name.replace("-", "_") in fn)
        relax = sum(size for size, _ in bodies.values())
        self.record("aot/build", dict(stats, code_kib=relax / 1024, own_kib=relax_own / 1024, code_ratio=relax / text,
                                      own_ratio=relax_own / own, rustc_code=text / 1024, rustc_own_code=own / 1024),
                    functions=len(bodies))
        ratios = {}
        calls = "5" if self.args.quick else "25"
        for kernel in output([native, "--list"], root, self.env).splitlines():
            try:
                rounds = []
                for turn in range(1 if self.args.quick else 3):
                    sides = [("rustc", [native]), ("relax", [self.jit, "run", "--ahead", "--quiet", name, "--release", "--offline", "--"])]
                    got = {}
                    for side, cmd in sides[::-1] if turn % 2 else sides:
                        log, _ = run([*cmd, kernel, calls], root, env)
                        found = re.findall(r"^UNTUNED " + kernel + r" (\d+) (\d+) (\d+) (.*)$", log, re.M)
                        if len(found) != 1:
                            raise ValueError(f"missing {side} measurement for {kernel}")
                        got[side] = found[0]
                    if got["rustc"][3] != got["relax"][3]:
                        raise ValueError(f"checksum mismatch: rustc {got['rustc'][3]}, Relax {got['relax'][3]}")
                    rounds.append(got)
                metrics = {}
                for i, metric in enumerate(("time_ratio", "instructions_ratio", "cycles_ratio")):
                    if all(int(side[i]) for r in rounds for side in r.values()):
                        metrics[metric] = statistics.median(int(r["relax"][i]) / int(r["rustc"][i]) for r in rounds)
                self.record("aot/" + kernel, metrics, checksum=rounds[0]["rustc"][3])
                for metric, ratio in metrics.items():
                    ratios.setdefault(metric, []).append(ratio)
            except (RuntimeError, ValueError) as exc:
                self.error("aot/" + kernel, exc)
        self.record("aot/geomean", {m: math.exp(sum(map(math.log, r)) / len(r)) for m, r in ratios.items()})

    def warmup(self):
        for name in REPRESENTATIVE:
            iters = 12 if self.args.quick else 60
            key = "warmup/" + name
            try:
                log, stats = run(self.jig("--warmup-curve", "--iters", str(iters), name),
                                 HERE, self.run_env, resources=True)
                lines = [s.split() for s in log.splitlines() if s.startswith("CURVE " + name + " ")]
                if len(lines) != 1 or len(lines[0]) != 10:
                    raise ValueError("missing curve row for " + name)
                fields = ("call1_ms", "calls_to_steady", "ms_to_steady", "steady_ms", "p95_ms", "p99_ms", "max_hitch_ms")
                stats.update(zip(fields, map(float, lines[0][2:-1])))
                checksum = lines[0][-1]
                ref = self.result["cases"].get("runtime/"+name, {}).get("checksum", checksum)
                if checksum != ref:
                    raise ValueError(f"curve checksum {checksum} differs from runtime {ref}")
                self.record(key, stats, checksum=checksum, calls=iters)
            except (ValueError, RuntimeError) as exc:
                self.error(key, exc)

    def checkout(self):
        if self.scratch is None:
            checkpoint()
            self.scratch = self.temp / "source"
            scratch_copy(self.scratch)
        return self.scratch

    def check(self):
        root = self.checkout()
        for pkg, (leaf, dep) in CHECKS.items():
            for engine in (["relax", "cargo"] if self.args.vs_cargo else ["relax"]):
                for ws in ([False] if self.args.quick else [False, True]):
                    key = f"check/{pkg}/{engine}"
                    if ws and engine == "cargo":
                        # Cargo checks the entire workspace irrespective of the selected package.
                        key = "check/workspace/cargo"
                        if key + "/workspace_cold" in self.result["cases"]:
                            continue
                    scope = self.temp / (pkg + engine + ("-ws" if ws else ""))
                    env = dict(self.env, RELAX_CACHE_DIR=str(scope/"cache"),
                               RELAX_STD=str(root/"libs/relax/compiler/std"), CARGO_TARGET_DIR=str(scope/"target"),
                               RELAX_CHECK_TIMES="1", RELAX_VERBOSE="1")
                    if engine == "cargo":
                        cmd = ["cargo", "check", "--offline", *(["--workspace"] if ws else ["-p", pkg])]
                    else:
                        cmd = [self.jit, "check", "--no-serve", "--verbose", *(["--workspace"] if ws else []), pkg]
                    steps = ["workspace_cold"] if ws else ["cold", "warm", "leaf_edit", "dep_edit"]
                    # Each edit is one change from the immediately preceding measured snapshot.
                    with contextlib.ExitStack() as edits:
                        for step in steps:
                            name = key + "/" + step
                            try:
                                checkpoint()
                                if step in ("leaf_edit", "dep_edit"):
                                    edits.enter_context(body_edit(root, leaf if step=="leaf_edit" else dep))
                                _, stats = run(cmd, root, env, resources=True)
                                self.record(name, stats)
                            except (RuntimeError, ValueError) as exc:
                                self.error(name, exc)
                                break

    def mem(self):
        root = self.checkout()
        tests = [self.jit, "test", "makepad-widgets-core", "--lib"]
        # test_pkg starts the library target as this child. BSD time's physical
        # footprint belongs to its direct child, so measure the test process itself.
        harness = [self.jit, "run", "--harness", "--profile", "test", "makepad-widgets-core", "--lib"]
        if self.args.quick:
            selected = ["--", "test_animated_image_gif_rejects_png_bytes"]
            tests += selected
            harness += selected
        check = [self.jit, "check", "--no-serve", "--verbose", "makepad-widgets-core"]
        for mode in ("one_job", "default_jobs", "test", "shape"):
            cmd = check
            if mode == "test":
                cmd = harness if sys.platform == "darwin" else tests
            elif mode == "shape":
                cmd = self.jig("shape")
            base = dict(self.env, RELAX_CACHE_DIR=str(self.temp / ("mem-"+mode)), RELAX_VERBOSE="1",
                        RELAX_STD=str(root/"libs/relax/compiler/std"))
            if mode == "test":
                base["RELAX_TEST_PACKAGE"] = "1"
            if mode == "one_job":
                base["RELAX_JOBS"] = "1"
            if mode == "shape":
                base.update(RELAX_CACHE="off", BENCH_WARM_MS="1500" if self.args.quick else "7000", BENCH_REPS="3")
            cwd = HERE if mode == "shape" else root
            for state in (["cold", "warm"] if mode == "test" else ["cold"]):
                key = f"mem/{mode}/{state}"
                try:
                    log, stats = run(cmd, cwd, base, resources=True)
                    if mode == "test" and not re.search(r"test result: (?:ok\. )?[1-9]\d* passed", log):
                        raise ValueError("test ran no passing cases")
                    self.record(key, stats)
                except (ValueError, RuntimeError) as exc:
                    self.error(key, exc)
                    break
            # Independent diagnostic run; tracing never inflates the RSS or wall measurement.
            if mode in ("test", "shape"):
                prefix = self.temp / ("fncost-"+mode)
                key = f"mem/{mode}/phase_cpu"
                try:
                    _, stats = run(tests if mode == "test" else cmd, cwd,
                                   dict(base, RELAX_CACHE_DIR=str(self.temp/("trace-"+mode)),
                                        RELAX_FN_COST=str(prefix)))
                    totals = {}
                    for file in self.temp.glob(prefix.name + ".*"):
                        with file.open() as stream:
                            for line in stream:
                                if line.startswith("phase\t"):
                                    _, _, _, phase, _, _, ns = line.split()
                                    totals[phase] = totals.get(phase, 0) + int(ns)
                    if not totals:
                        raise ValueError(f"no compiler phase trace for {mode}")
                    stats.update({p+"_exclusive_cpu_ms": ns/1e6 for p, ns in totals.items()})
                    self.record(key, stats)
                except (ValueError, RuntimeError) as exc:
                    self.error(key, exc)

def markdown(result):
    cases = result["cases"]
    print("# Relax benchmark scorecard\n")
    print(f"{result['system']} {result['arch']}, revision `{result['revision']}`, {result['status']}.\n")
    for warning in result.get("native_build_warnings", []):
        print(f"* Native build diagnostic: {warning}")
    runtime = sorted(((k, v) for k, v in cases.items() if "ratio" in v.get("metrics", {})),
                     key=lambda kv: -kv[1]["metrics"]["ratio"])
    if runtime:
        print("| Kernel | LLVM ms | Relax ms | Ratio | Checksum | O3 kernel installed |")
        print("|---|---:|---:|---:|---:|---|")
        for key, case in runtime:
            m = case["metrics"]
            print(f"| {key.split('/')[-1]} | {m['llvm_ms']:.3f} | {m['relax_ms']:.3f} | {m['ratio']:.3f} | {case['checksum']} | {case['kernel_o3']} |")
        print(f"\n{len(runtime)}/36 checksums matched.\n")
        for group in ("legacy30", "full36"):
            case = cases.get("runtime/"+group)
            if case:
                print(f"* {group}: geomean {case['metrics']['geomean']:.3f}×, median {case['metrics']['median']:.3f}×")
    for pillar in ("warmup", "aot", "check", "mem"):
        rows = [(k,v) for k,v in cases.items() if k.startswith(pillar+"/") and v["status"] == "ok"]
        if rows:
            print(f"\n## {pillar}\n\n| Case | Metric | Value |\n|---|---|---:|")
            for key, case in rows:
                for name, value in case["metrics"].items():
                    print(f"| {key} | {name} | {value:.3f} |")
    for key, case in cases.items():
        if case["status"] == "failed":
            print(f"\n**FAILED** `{key}`\n\n```text\n{case['error']}\n```")


def compare(result, baseline):
    print("\n## Baseline comparison\n")
    for setting in ("schema", "system", "arch", "cpu", "quick"):
        if result[setting] != baseline.get(setting):
            raise ValueError(f"incompatible baseline {setting}: {baseline.get(setting)} vs {result[setting]}")
    print("| Case | Metric | Baseline | Current | Delta | Flag |\n|---|---|---:|---:|---:|---|")
    flags = []
    def row(key, metric, old, new, delta, flag):
        print(f"| {key} | {metric} | {old} | {new} | {delta} | {flag} |")
        if flag in ("REGRESSION", "MISMATCH", "MISSING", "FAILED"):
            flags.append(f"{key}/{metric}: {flag}")
    lower = {"ratio", "geomean", "median", "calls_to_steady", "o3_retiers"}
    for key in sorted(set(result["cases"]) | set(baseline["cases"])):
        if key.split("/")[0] not in result["pillars"]:
            continue
        old, new = baseline["cases"].get(key), result["cases"].get(key)
        if not old or not new or old["status"] != "ok" or new["status"] != "ok":
            flag = "MISSING" if not new else "FAILED" if new["status"] != "ok" else "NEW"
            row(key,"case",old and old["status"],new and new["status"],"—",flag)
            continue
        if "checksum" in old or "checksum" in new:
            a,b = old.get("checksum"),new.get("checksum")
            row(key,"checksum",a,b,"—","match" if a==b else "MISMATCH")
        for metric in sorted(set(old["metrics"]) | set(new["metrics"])):
            a,b = old["metrics"].get(metric),new["metrics"].get(metric)
            if a is None or b is None:
                row(key,metric,a,b,"—","MISSING" if b is None else "NEW")
                continue
            delta = (b/a-1)*100 if a else 0 if not b else None
            regression = ((metric in lower or metric.endswith(("_ms","_s","_mib","_kib","_ratio"))) and b > 1.05*a
                          or metric in ("prep_hit_pct", "crate_verdicts_reused") and b < 0.95*a)
            # Zero calls is the sentinel for no observed steady window.
            if metric in ("calls_to_steady","ms_to_steady") and (not a or not b):
                regression = bool(a and not b)
            row(key,metric,f"{a:.3f}",f"{b:.3f}",f"{delta:+.1f}%" if delta is not None else "from zero",
                "REGRESSION" if regression else "")
    return flags


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--pillar", default="all", help="all or comma-separated runtime,warmup,aot,check,mem")
    ap.add_argument("--out", type=Path)
    ap.add_argument("--compare", type=Path, metavar="BASELINE")
    ap.add_argument("--vs-cargo", action="store_true")
    ap.add_argument("--quick", action="store_true")
    args = ap.parse_args()
    pillars = ["runtime", "warmup", "aot", "check", "mem"] if args.pillar=="all" else args.pillar.split(",")
    if not pillars or set(pillars)-{"runtime","warmup","aot","check","mem"} or len(set(pillars)) != len(pillars):
        ap.error("invalid --pillar")
    baseline = json.loads(args.compare.read_text()) if args.compare else None
    result = dict(schema=1, system=platform.system(), arch=platform.machine(), quick=args.quick,
                  vs_cargo=args.vs_cargo, pillars=pillars, revision="unknown", cases={}, status="complete")
    try:
        result["revision"] = output(["git", "rev-parse", "HEAD"]).strip()
        result["cpu"] = cpu_model()
        result["rustc"] = output(["rustc", "-vV"]).strip()
        with tempfile.TemporaryDirectory(prefix="relax-bench-", dir="/tmp") as tmp:
            suite = Suite(args, Path(tmp), result)
            suite.setup()
            for pillar in pillars:
                try:
                    getattr(suite, pillar)()
                except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as exc:
                    suite.error(pillar, exc)
    except YieldRequested:
        result["status"] = "yielded"
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as exc:
        result["cases"]["setup"] = dict(status="failed", error=str(exc))
    if any(c["status"] == "failed" for c in result["cases"].values()):
        result["status"] = "failed"
    markdown(result)
    if baseline is not None and result["status"] != "yielded":
        try:
            result["comparison_flags"] = compare(result, baseline)
        except (KeyError, ValueError) as exc:
            result["comparison_flags"] = [str(exc)]
            print(f"Baseline comparison failed: {exc}", file=sys.stderr)
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile("w", dir=args.out.parent, delete=False) as f:
            json.dump(result, f, indent=2, allow_nan=False)
            f.write("\n")
        os.replace(f.name, args.out)
    return int(result["status"] == "failed" or bool(result.get("comparison_flags")))


if __name__ == "__main__":
    sys.exit(main())
