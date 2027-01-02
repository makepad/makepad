#!/usr/bin/env python3
"""native_compare.py <reds> <known> <seconds>: the tests bucket's tests that failed under the JIT, run natively by name.

A test that passes under rustc and fails under the JIT is a Relax bug, whoever's landing it is laid to. <reds>: a line
per failed unit (land_gate.sh testrun_one: unit, package, target words, apps it ran, file of its failing tests, by
tabs). <known>: earlier runs' answers for units still red (`<unit> :: <test>=<answer> ..` by `;`, bucket.rs native_env):
a test is run once while it stays red. For each unit:

  GATENATIVE <unit> :: <test>=<answer> ..      pass, fail, none (no such test natively) or unbuilt
  RELAX-BUG <unit> :: <test> ..                pass natively, fail under the JIT

`pass` is a pass at --release and again at the profile the JIT ran it at (release-checks): a debug assertion's failure is
no JIT bug, and that profile's second copy of the crates is built only for a test that needs it. A unit that starts apps
is not compared: its apps run under the JIT either way. No answer changes the gate's verdict; what does not fit in
<seconds>, or in a box wanted for timed work ($DEVHUB_YIELD), waits for the next run.
"""
import os
import re
import signal
import subprocess
import sys
import time

RESULT = re.compile(r"^test (\S+)(?: - should panic)? \.\.\. .*?(ok|FAILED|ignored)\b")
# a test's own output can stand between its `...` and its result, on lines of its own
START = re.compile(r"^test (\S+)(?: - should panic)? \.\.\. ")


def results(text):
    """Each test's result; a name in several targets has its worst."""
    got, name = {}, None
    for line in text.splitlines():
        started = START.match(line)
        if started:
            name = started[1]
        said = RESULT.match(line)
        word = said[2] if said else line.strip() if line.strip() in ("ok", "FAILED") else None
        if name and word in ("ok", "FAILED"):
            got[name] = "fail" if word == "FAILED" or got.get(name) == "fail" else "pass"
            name = None
    return got


def run(command, seconds):
    """Its exit code and output; None as the code when it had not ended in time."""
    env = dict(os.environ, MAKEPAD_HIDE_WINDOWS="1", MAKEPAD_MUTE="1")
    child = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                             env=env, text=True, errors="replace", start_new_session=True)
    try:
        out, _ = child.communicate(timeout=max(1, seconds))
        return child.returncode, out
    except subprocess.TimeoutExpired:
        os.killpg(child.pid, signal.SIGKILL)
        return None, child.communicate()[0]


def compare(package, target, tests, until):
    """Each test's native answer, and why none when there is none."""
    answers, left = {}, tests
    for profile in (["--release"], ["--profile", "release-checks"]):
        command = ["cargo", "test", *profile, "-p", package, *target, "--no-fail-fast", "--", *left, "--exact"]
        code, out = run(command, until - time.monotonic())
        if code is None:
            return None, f"`{' '.join(command[:6])} ..` had not ended in its time"
        got = results(out)
        if code != 0 and "running " not in out:
            return {**answers, **{t: "unbuilt" for t in left}}, next((l for l in out.splitlines() if l.startswith("error")), "")
        # (a run that died names no result for the test it died in, nor for those after it)
        ended = out.count("test result:") >= len(re.findall(r"^running \d+ tests?$", out, re.M))
        gone = "none" if ended else "fail"
        answers.update({t: got.get(t, gone) for t in left})
        left = [t for t in left if answers[t] == "pass"]
        if not left:
            break
    return answers, None


def main():
    reds, known_file, seconds = sys.argv[1], sys.argv[2], float(sys.argv[3])
    known = {}
    for group in (open(known_file).read() if os.path.exists(known_file) else "").split(";"):
        unit, sep, tests = group.partition(" :: ")
        if sep:
            known[unit] = dict(t.rpartition("=")[::2] for t in tests.split())
    until = time.monotonic() + seconds
    for line in open(reds).read().splitlines():
        unit, package, target, apps, failed = line.split("\t")
        if apps != "0":
            print(f"native: {unit}: not compared: the apps it starts run under the JIT either way")
            continue
        tests = open(failed).read().split()
        before = known.get(unit, {})
        answers = {t: before[t] for t in tests if t in before}
        new = [t for t in tests if t not in before]
        if new:
            if os.environ.get("DEVHUB_YIELD") and os.path.exists(os.environ["DEVHUB_YIELD"]):
                print(f"native: {unit}: not compared: its box is wanted for timed work")
                continue
            if time.monotonic() >= until:
                print(f"native: {unit}: not compared: the run's {seconds:.0f} s for it are used")
                continue
            got, why = compare(package, target.split(), new, until)
            if why:
                print(f"native: {unit}: {why[:300]}")
            answers.update(got or {})
        if answers:
            print(f"GATENATIVE {unit} :: " + " ".join(f"{t}={a}" for t, a in sorted(answers.items())))
        bugs = sorted(t for t, a in answers.items() if a == "pass")
        if bugs:
            print(f"RELAX-BUG {unit} :: {' '.join(bugs)}")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
