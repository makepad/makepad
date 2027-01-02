#!/bin/bash
# land_gate.sh <fast <base> <cbase>|hot <base> <cbase>|testrun <base> <cbase>|tests <base> <cbase>|deps <base> <cbase>|checks <base> <cbase>|libs|full|full-a|full-b|full-t|stage>: checks under a devhub lease.
# The fast and hot buckets check a landed work/main tip against their previous tip. They never block landing.
#   full  : build (0 warnings), rustc-check, relax-compiler libtest build, x64 relax tests, tier fuzzer (fixed
#           seeds block, random batch never), makepad check of the 7 gate packages + Stage, headless Calc+Stage
#           present, boundary (provided_sweep.sh audits of the six smoke apps), warm_zero (Calculator: the warm launch shows no JIT spinner), warm_after_app_edit (Sandbox: a
#           new item in an app file stays warm: first compiles and main's lazy work after the present counted), warm_after_hal (a HAL body edit keeps the stored builds), inspect_cold
#           (inspect during a cold start never stalls the app), relaunch (in-place relaunches keep the app alive,
#           show new first frames with the window kept and state handed over, and have no faults), diff_fast, zone leg
#   full-a/full-b/full-t: full in three (STEPS_A: cargo legs, checks, presents; STEPS_B: the other JIT runtime legs;
#           STEPS_T: the legs whose verdicts are times), A and B on two shared nodes at once, T on a timed lease's
#           box; together exactly the steps of full
#   fast  : the JIT binary of the landed tree (kept or built here, 0 warnings), devhub's binary when changed,
#           checks, boundary audits and warm presents of the affected set across the bucket's landings, plus affected JIT suites,
#           one cargo check of the test targets the landings reach (both repos; step_testcheck), and the wasm32
#           check of makepad-platform and makepad-widgets (step_wasmcheck); beside them, the restart statics check
#           (restart_statics.py: start_statics, join_statics); for a JIT change, the warm start under
#           RELAX_WARM_STRICT (cache_warm_iter_end: step_warm_strict).
#           GATE_PROVEN skips units whose inputs already passed. GATE_RETRY (fast and hot; units joined by ;) names
#           what failed earlier and has not passed since: gated whatever the diff reaches, until it passes.
#   hot   : boot the directly touched apps and always Calculator (one small drawing app: a broken draw path
#           fails every app) on a Linux node's warm JIT, then settle for 3 s; then the GPU guards of the packages
#           the landing reaches (affected.py GUARDS, step_guards). A red present or guard runs once more on this box
#           at this tip before anyone is named (`rerun`, main 11-24), as the mac gate's units do (mac_tests.sh): green
#           there it is a flake (GATEFLAKE <unit> :: <its first run's failing tests>, the hub's flake list, bucket.rs
#           record_flake) and ok; red again it fails with the rerun's lines. Both runs' outputs go into the lease's
#           keep dir (GATEOUT).
#   stage : build, makepad check makepad-stage, headless Stage present (commercial-only branches)
#   testrun: the tests bucket: the tests of the changed packages and the gate packages the landings reach, the
#           smoke set and JIT checks too when they reach the JIT (affected.py --runs: the fast bucket's selection,
#           both repos) run under the tree's JIT (`makepad test <pkg> --profile release-checks`), one unit `test <pkg>` each, slowest first
#           (GATE_TIMES); with GATE_QUEUE=1 a shard of the
#           run (one lease and box each) takes them a unit at a time from the queue its shards share (next_told).
#           GATE_PROVEN skips a package whose inputs passed; GATE_RETRY runs what failed until it passes;
#           GATE_FULL=1 runs every package's (the full bucket). After landing; it gates nothing.
#           GATE_ONLY (units joined by ;) runs those units alone: a run's units a lost shard left without verdicts.
#           A target measured past GATE_SPLIT_S runs in parts, its tests dealt by their last measures
#           (GATE_TEST_TIMES, deal_part).
#           A unit whose processes hold more than its ceiling (GATE_CEILING_MB) is stopped and fails MEMORY, with what
#           held it; with GATE_COMPARE=1 a test that failed under the JIT runs natively by name, and one that passes
#           there is said a Relax bug (RELAX-BUG, native_compare.py).
#   tests : the fast bucket's test-target check alone (step_testcheck), in any cargo workspace (merge_break.sh)
#   deps  : the fast bucket's depcheck alone (affected.py's cargo lines, step_depcheck), in any cargo workspace
#           holding the gate's packages (merge_break.sh)
#   checks: the fast bucket's JIT checks and boundary audits alone (affected.py's check and boundary lines, step_qcheck)
#           with the tree's own JIT, in any cargo workspace holding the gate's packages (jit_break.sh)
#   libs  : `makepad check` of every library of the root workspace, both repos (affected.py --libs, step_qcheck):
#           the tests bucket's sweep when its landings reach the JIT, and the full bucket's, a shard of its own
# Every mode runs in place: a devhub rev lease runs in the node's ONE tree (its synced checkout, moved to the gated
# commits: only changed files get new mtimes), with the node's one target, JIT binary and JIT cache, so it is warm.
# Prints "NODEGATE-OK <summary>" or "NODEGATE-FAIL: <steps>"; exit 0 / 1. Every step is a function named step_*;
# the zone leg is the ONE function step_zone (settle_stress.sh).
# Fast bucket proofs: GATE_PROVEN in (units joined by ;), GATEUNIT verdicts out.
# A failed unit names its output files in the run's kept logs (GATEOUT <unit> :: <file>..): the bucket keeps them
# under the lease's id, where `devhub job result L<id>` reads them.
mode=${1:-full}
export JIT_SUITES=${JIT_SUITES:-makepad-csg-brep-kernel-core makepad-csg-brep-sweep makepad-csg-brep-blend makepad-csg-brep-offset}
proven() { case ";${GATE_PROVEN:-};" in *";$1;"*) return 0;; *) return 1;; esac; }
unit_line() { echo "GATEUNIT $1 $2"; }
# a failed step no unit stands for: its fail word (its key, or a word with its details) and a line of its own,
# GATESTEP fail <key>, which the bucket reads it from. Read off NODEGATE-FAIL, where a unit's words stand beside
# the steps', a run red at statics beside three failing units read as a pass of statics, and the next red named
# seven landings for a static one landing three runs before had added (11-16).
# A step of known_red.allow is said (GATEKNOWN) and fails nothing.
step_fail() {
  local why
  why=$(known_red "$1")
  if [ -n "$why" ]; then known_said="$known_said $1 "; echo "GATEKNOWN fail $1 :: $why"; return 0; fi
  fail="$fail ${2:-$1}"; echo "GATESTEP fail $1"
}
known_said=""
known_red() { awk -v n="$1" '$1 == n { $1 = $2 = ""; sub(/^ +/, ""); print; exit }' "${KNOWN_RED:-$here/known_red.allow}"; }
# known_pass <STEP name>: that step's known reds which it did not say this time
known_pass() {
  local name
  for name in $(awk -v s="$1" '!/^#/ && $2 == s { print $1 }' "${KNOWN_RED:-$here/known_red.allow}"); do
    case "$known_said$fail " in *" $name "*) ;; *) echo "GATEKNOWN ok $name :: it passed: its line can go from known_red.allow";; esac
  done
}
# a helper a unit runner shares (check_pkg, present) run as a step: what it fails, the step's
as_step() {
  local was=$fail code w words
  "$@"; code=$?
  read -r -a words <<< "${fail#"$was"}"
  for w in "${words[@]}"; do echo "GATESTEP fail $w"; done
  return $code
}
unit_of() { echo "$1 $2${4:+ }${*:4}"; }
T=${CARGO_TARGET_DIR:-$PWD/target}
here=$(cd "$(dirname "$0")" && pwd)
# the node's one JIT through cargo (rebuilt when its sources changed, a ~0.2 s no-op otherwise)
B="cargo run --profile host -q --manifest-path $PWD/Cargo.toml -p makepad-run --bin makepad --"
# the profile of every JIT test run here, as `devhub test` runs it (lease/mod.rs JIT_TEST_PROFILE): release
# with cargo test's checks, debug assertions and overflow checks on. Cargo-routed tests stay --release.
TP="--profile release-checks"
log=$(mktemp -d "${TMPDIR:-/tmp}/landgate.XXXXXX") || exit 2
# tmpfs /tmp on the nodes: orphaned gate dirs filled it and crashed a hosted app. A failed gate's step logs
# (proofs, presents, depcheck) go to the lease's keep dir first, which its holder copies to the master
KEEP_LOGS=$here/keep_logs.sh
run_dir=${log##*/}
stage_manifest() {
  [ -n "${DEVHUB_KEEP:-}" ] || return 0
  python3 -I "$here/test_failures.py" --manifest "$log/manifest/staged.jsonl" "$@" 4>&-
}
manifest_now() {
  [ -n "${DEVHUB_KEEP:-}" ] || return 0
  python3 -I "$here/test_failures.py" --manifest "$DEVHUB_KEEP/$run_dir/gate-manifest.jsonl" \
    --run-pointer "$DEVHUB_KEEP/gate-run.${DEVHUB_LEASE:-local}" "$run_dir" "$@" 4>&-
}
keep_gate_logs() {
  [ -n "${DEVHUB_KEEP:-}" ] || return 0
  bash "$KEEP_LOGS" "$log" "$run_dir" || return 1
  local pointer="$DEVHUB_KEEP/gate-run.${DEVHUB_LEASE:-local}"
  if [ -s "$log/manifest/staged.jsonl" ]; then
    python3 -I "$here/test_failures.py" --flush-manifest "$log/manifest/staged.jsonl" \
      "$DEVHUB_KEEP/$run_dir/gate-manifest.jsonl" --run-pointer "$pointer" "$run_dir" 4>&-
  elif [ -d "$DEVHUB_KEEP/$run_dir" ]; then
    python3 -I "$here/test_failures.py" --run-pointer "$pointer" "$run_dir" 4>&-
  fi
}
# a tests unit's stall is said (GATEBUSY: testrun_one's watch) once its tests give no new result for BUSY_TIMES its
# last measure, at least BUSY_FLOOR_S: the check-in's own bound for a slow unit (bucket.rs SLOW_TIMES, SLOW_FLOOR_S)
BUSY_TIMES=3 BUSY_FLOOR_S=600
# The most a unit's processes may hold together before its watch stops it (unit_watch_body.sh, MEMORY): GATE_CEILING_MB
# (default 32 GB; 0: none), and never under CEILING_TIMES the unit's last peak. A limit of these runs, not of the JIT:
# in two months of the tests buckets it lies over every unit that passed, and under 14 that ran away to 38-41 GB.
CEILING_FLOOR_MB=${GATE_CEILING_MB:-32768} CEILING_TIMES=3
trap '[ -z "$fail" ] || keep_gate_logs; rm -rf -- "$log"' EXIT
fail=""; sum=""
# The run's queue values (GATE_PROVEN, GATE_TIMES, GATE_PEAKS, GATE_JOBS, GATE_APPS, GATE_TEST_TIMES, GATE_NATIVE) are read in this shell
# alone, never passed on in the environment, and the python helpers read them from files ($queue/<name>): a devhub
# bucket hands them over as files of $GATE_QUEUE_DIR (its lease's input, bucket.rs QueueInput); a hand run's values
# from the environment are written to files here. In the environment every process of the units inherited them,
# 88-140 KB growing with the queue, and a JIT that packed its run's environment into one string failed its exec past
# 128 KiB, a red part of the Fab bin in every tests run on one box (11-19); Linux takes no single argument over that.
QUEUE_VARS="GATE_PROVEN GATE_TIMES GATE_PEAKS GATE_JOBS GATE_APPS GATE_TEST_TIMES GATE_NATIVE"
if [ -n "${GATE_QUEUE_DIR:-}" ]; then
  queue=$GATE_QUEUE_DIR
  for v in $QUEUE_VARS; do
    if [ -f "$queue/$v" ]; then printf -v "$v" '%s' "$(< "$queue/$v")"; else printf -v "$v" '%s' ""; fi
  done
else
  queue=$log/queue; mkdir -p "$queue"
  for v in $QUEUE_VARS; do printf '%s' "${!v:-}" > "$queue/$v"; done
fi
export -n $QUEUE_VARS GATE_QUEUE_DIR
# The master classifies before acquiring either lease; the shell only carries its verdict.
if [ -n "${DEVHUB_ARM64_VERDICT:-}" ]; then
  echo "$DEVHUB_ARM64_VERDICT"
  sum="$sum $DEVHUB_ARM64_VERDICT"
fi
echo "GATE $mode: steps before (a pool box, 10-30, in series 932 s): build 82 s, rustc_check 17, libtest_build 38, x64_tests 25, fuzz 164, checks 29, presents 27 (calc 8 + stage 19), warm_zero 30, warm_hal 49, warm_app_edit 159, inspect_cold 41, relaunch 44, diff 204, zone 18; after: the STEP lines"
export RELAX_STD=$PWD/libs/relax/compiler/std

step_build() {
  # short messages: each line names its file (loader_build.sh)
  CARGO_INCREMENTAL=0 cargo build --profile host -p makepad-run -p makepad-remote --bin makepad --bin makepad-launcher --bin makepad-remote -j${CARGO_BUILD_JOBS:-8} --message-format short > "$log/build" 2>&1 || { step_fail build; tail -20 "$log/build"; return 1; }
  said='^([^ :]+:[0-9]+:[0-9]+: )?(warning|error)'
  if grep -E "$said" "$log/build" | grep -qv sandbox; then grep -E "$said" "$log/build" | grep -v sandbox | head -20; step_fail build-warnings; return 1; fi
}
# a tracked file naming a private address, path or host: except hot, it costs a small build
step_private() {
  watched_step private "$log/private" cargo run -q --profile host -p makepad-private-check || { head -20 "$log/private"; [ -s "$log/private.hung" ] || step_fail private; }
}
# every static of the JIT's crates is reset at a run's end or stays with a reason (restart_statics.py): one a
# landing adds unlisted fails the fast bucket of that landing. Sources only, one core for 10-25 s: it runs beside
# the bucket's other steps (start_statics) and joins before the verdict (join_statics).
start_statics() {
  statics=""
  [ -f tools/run/fixture/restart_statics.py ] || return 0
  ( python3 tools/run/fixture/restart_statics.py > "$log/statics" 2>&1; echo $? > "$log/statics.code" ) & statics=$!
}
join_statics() {
  [ -n "$statics" ] || return 0
  wait "$statics"
  tail -1 "$log/statics"
  if [ "$(cat "$log/statics.code" 2>/dev/null)" != 0 ]; then
    grep -v '^restart_statics: ' "$log/statics" | head -20; step_fail statics
  fi
}
step_rustc_check() {
  CARGO_INCREMENTAL=0 cargo check --release -p makepad-widgets -j${CARGO_BUILD_JOBS:-8} > "$log/rustc" 2>&1 || { grep -E "^error" -A6 "$log/rustc" | head -20; step_fail rustc-check; }
}
step_libtest_build() {
  CARGO_INCREMENTAL=0 cargo test --release -p relax-compiler --lib --no-run -j${CARGO_BUILD_JOBS:-8} > "$log/libtest" 2>&1 || { grep -E "^error" -A6 "$log/libtest" | head -20; step_fail relax-compiler-libtest-build; }
}
check_pkg() { # check_pkg <label> <pkg> <dir> [check options: --also=<libs> from affected.py's feature flips]
  # on CHECK_JOBS threads when step_qcheck runs it beside others, else on the lease's
  if [ -n "${check_out:-}" ]; then
    (cd "$3" && busy_unit=$unit watched "$check_out" env ${CHECK_JOBS:+RELAX_JOBS=$CHECK_JOBS MAKEPAD_CPU_CORES=$CHECK_JOBS} $B check "${@:4}" "$2")
    if watch_hung "$check_out" "$unit"; then fail="$fail $1"; return 1; fi
    full=$(< "$check_out")
  else
    full=$(cd "$3" && ${CHECK_JOBS:+env RELAX_JOBS=$CHECK_JOBS MAKEPAD_CPU_CORES=$CHECK_JOBS} $B check "${@:4}" "$2" 2>&1)
  fi
  # a flip's lib the program build does not compile (a provided crate behind the HAL, e.g. makepad-render
  # in makepad-run-android): no build of <pkg> compiles it under the flip; the lib's own check stands
  if echo "$full" | grep -qE "^relax check: --also [^ ]+: not in [^ ]+'s build$"; then
    echo "$1: $(echo "$full" | grep -oE -- "--also [^ ]+: not in [^ ]+'s build" | head -1) (not compiled there)"; return 0
  fi
  line=$(echo "$full" | grep -E " errors$|load error" | sed "s/^.*all, /$1: /")
  # the errors themselves (bare `path:line:col: message` lines and their notes), not the stats lines; a check
  # that stopped before its count (a crash, a JIT's exit) its stream's end, its relax lines too, where a run says
  # why it stopped: the head of a crashed check's stream was all its red kept, the reason cut at line 60 (11-18)
  if [ -z "$line" ]; then
    echo "$1: no count of its errors came; its stream's last lines:"; echo "$full" | grep -vE "^ *$" | tail -40
  else
    echo "$line" | grep -qE "^$1: 0 errors$" || echo "$full" | grep -vE "^relax check:|^relax |^ *$" | head -60
  fi
  echo "$line"; echo "$line" | grep -qE "^$1: 0 errors$" || fail="$fail $1"
  # a warning fails it too (0 warnings; devhub ci's Judge::Check the same): only errors counted here, and two
  # dead-code warnings of the JIT build stood from 10-31
  warn=$(echo "$full" | grep -E ':[0-9]+:[0-9]+: warning: ')
  [ -z "$warn" ] || { echo "$warn" | head -20; echo "$1: $(echo "$warn" | wc -l | tr -d ' ') warnings"; fail="$fail $1-warnings"; }
}
step_checks() {
  local lr
  lr=$(python3 -I tools/run/fixture/test_live_replay.py 2>&1) || { echo "$lr"; step_fail live-replay-test; }
  for p in makepad-example-counter makepad-app-calculator makepad-platform makepad-draw makepad-widgets makepad-widgets-core; do as_step check_pkg $p $p .; done
  step_check_stage
  cr=$(bash tools/run/fixture/check_reject.sh 2>&1); echo "$cr"; case "$cr" in *"check_reject: ok"*) ;; *) step_fail check-reject;; esac
  mb=$(bash tools/run/fixture/merge_break.sh 2>&1); echo "$mb"; case "$mb" in *"merge_break: ok"*) ;; *) step_fail merge-break;; esac
  jb=$(bash tools/run/fixture/jit_break.sh 2>&1); echo "$jb"; case "$jb" in *"jit_break: ok"*) ;; *) step_fail jit-break;; esac
  lt=$(GATE_KEEP_RUN_DIR="$run_dir" bash tools/run/fixture/lazy_typeck.sh 2>&1); echo "$lt"; case "$lt" in *"lazy_typeck: ok"*) ;; *) step_fail lazy-typeck;; esac
  ag=$(bash tools/run/fixture/agree.sh 2>&1); echo "$ag"; case "$ag" in *"agree: ok"*) ;; *) step_fail agree;; esac
  # the compiler's test files agree.sh does not list, each in the file form under rustc and the JIT
  co=$(bash tools/run/fixture/corpus.sh 2>&1); echo "$co"; case "$co" in *"corpus: ok"*) ;; *) step_fail corpus;; esac
  ct=$(bash tools/run/fixture/check_targets.sh 2>&1); echo "$ct"; case "$ct" in *"check_targets: ok"*) ;; *) step_fail check-targets;; esac
  tr=$(bash tools/run/fixture/test_run.sh 2>&1); echo "$tr"; case "$tr" in *"test_run: ok"*) ;; *) step_fail test-run;; esac
  gu=$(bash tools/run/fixture/guard_units.sh 2>&1); echo "$gu"; case "$gu" in *"guard_units: ok"*) ;; *) step_fail guard-units;; esac
  js=$(bash tools/run/fixture/jit_suites.sh 2>&1); echo "$js"; case "$js" in *"jit_suites: ok"*) ;; *) step_fail jit-suites;; esac
  cu=$(bash tools/run/fixture/cargo_units.sh 2>&1); echo "$cu"; case "$cu" in *"cargo_units: ok"*) ;; *) step_fail cargo-units;; esac
  tf=$(bash tools/run/fixture/tests_features.sh 2>&1); echo "$tf"; case "$tf" in *"tests_features: ok"*) ;; *) step_fail tests-features;; esac
  # (the checks above built this tree's JIT)
  jit=${CARGO_TARGET_DIR:-$PWD/target}/host/makepad
  se=$(bash libs/relax/compiler/tests/strict_errors/run.sh "$jit" 2>&1); printf '%s\n' "$se" > "$log/strict-errors"; echo "$se" | grep -E 'FAILED|^strict_errors'; case "$se" in *"strict_errors: ok"*) ;; *) step_fail strict-errors;; esac
  # `makepad check --json`'s rows: codes, phases and suggestions as the producers recorded them
  cj=$(bash libs/relax/compiler/tests/check_json/run.sh "$jit" 2>&1); printf '%s\n' "$cj" > "$log/check-json"; echo "$cj" | grep -E '^[-+]\{|^unexpected|^check_json' | cut -c1-230; case "$cj" in *"check_json: ok"*) ;; *) step_fail check-json;; esac
  # a program three times on one fresh disk cache: the third run compiles nothing and runs no initializer
  # (std's code is recorded and linked like the program's, its statics' values come from the cache)
  cw=$(bash libs/relax/compiler/tests/cache_warm_statics/run.sh "$jit" 2>&1); printf '%s\n' "$cw" > "$log/cache-warm-statics"; echo "$cw" | grep -E '^cache_warm_statics' | cut -c1-230; case "$cw" in *"cache_warm_statics: ok"*) ;; *) step_fail cache-warm-statics;; esac
  # a build script of a workspace mounted from a git store, as a devhub overlay's is: its child run inherits
  # the mount's std, a path on no disk, with the mount table
  mm=$(bash libs/relax/compiler/tests/mounted_build_script/run.sh "$jit" 2>&1); printf '%s\n' "$mm" > "$log/mounted-build-script"; case "$mm" in *"mounted_build_script: ok"*) echo "$mm" | grep -E '^mounted_build_script';; *) echo "$mm" | tail -9 | cut -c1-230; step_fail mounted-build-script;; esac
  # (its whole output kept in the run's logs, a failing case's last session lines with it; here every case's
  # messages, an exit or a missing run as well as an edit's)
  python3 libs/relax/compiler/tests/live/run_cases.py --makepad "$jit" > "$log/live-cases" 2>&1 || step_fail live-cases; grep -aE '^(FAIL|XPASS|live cases)|^         [^|]' "$log/live-cases" | cut -c1-230
  # code a rejected edit left invalidated while a thread was inside it: the return into it parks, with its report
  # (its whole output kept in the run's logs; a failure shows its steps' detail and names the file)
  python3 libs/relax/compiler/tests/live_invalid/run.py --makepad "$jit" > "$log/live-invalid" 2>&1 || { step_fail live-invalid; grep -aE '^(FAIL|  )' "$log/live-invalid" | head -40 | cut -c1-230; stage_manifest --kind unit --unit live-invalid live-invalid; echo "GATEOUT live-invalid :: live-invalid"; }; grep -aE '^live invalid' "$log/live-invalid" | cut -c1-230
  # an added item beside Self::Variant patches; a layout edit names the frame that needs a restart
  python3 libs/relax/compiler/tests/live_selfvariant/run.py --makepad "$jit" > "$log/live-selfvariant" 2>&1 || { step_fail live-selfvariant; grep -aE '^FAIL' "$log/live-selfvariant"; stage_manifest --kind unit --unit live-selfvariant live-selfvariant; echo "GATEOUT live-selfvariant :: live-selfvariant"; }; grep -aE '^live selfvariant' "$log/live-selfvariant"
}
# the real-time case beside two more copies of itself: their compiles stay off its thread's cores. Its verdict is the
# real-time thread's longest call, a time: only a box of its own says it (STEPS_T). On a shared pool box, beside
# interactive sessions that box admits past its cores, all three copies missed their v1 output once (30 of 16 cores
# reserved, 11-22). Its single copy stays in step_checks' live cases, the shared box's smoke of it.
step_rt_lock_copies() {
  local jit=${CARGO_TARGET_DIR:-$PWD/target}/host/makepad
  # (its whole output kept in the run's logs, as every step's is: a failed gate keeps $log, keep_logs.sh)
  # (its failure names the copies that failed and each one's longest call: `rt-lock-copies[1:5289us,3:5056us]`)
  python3 libs/relax/compiler/tests/live/run_cases.py --makepad "$jit" --only rt_lock --copies 3 > "$log/rt-lock-copies" 2>&1 || { step_fail rt-lock-copies "rt-lock-copies[$(sed -nE -e 's/^ *copy ([0-9]+): .*stall ([0-9]+) us.*/\1:\2us/p' -e t -e 's/^ *copy ([0-9]+): .*/\1/p' "$log/rt-lock-copies" | paste -sd, -)]"; stage_manifest --kind unit --unit rt-lock-copies rt-lock-copies; echo "GATEOUT rt-lock-copies :: rt-lock-copies"; }; grep -aE '^(FAIL|XPASS|live cases)|^         [^|]|copy [0-9]' "$log/rt-lock-copies" | cut -c1-230
}
step_check_stage() { as_step check_pkg stage makepad-stage apps/commercial; }
told_stop() {
  [ -n "${DEVHUB_TOLD:-}" ] && [ -r "$DEVHUB_TOLD" ] || return 1
  awk -v p="stop $1 :: " 'index($0, p) == 1 {
    r = substr($0, length(p) + 1); i = index(r, " :: ")
    if (i) { who = substr(r, 1, i - 1); msg = substr(r, i + 4) }
    else { who = r; sub(/ ::$/, "", who); msg = "" }
    if (who == "") who = "main"
    print "stopped by " who (msg != "" ? ": " msg : ""); f = 1; exit
  } END { exit !f }' "$DEVHUB_TOLD"
}
present() { # present <name> <dir> <pkg args...>: headless cold run from a fresh home; 1 when the app reports `present`
  name=$1; dir=$2; shift 2
  s=$log/hrun-$name; mkdir -p "$s" "$s/tmp"
  # its own empty app data and home (gone with $log): nothing an earlier run left in the tree or the box (a
  # draft another synth left open in the tree's local/synth reopened with 9 script errors); the same list as
  # tools/ci_leg/src/smoke.rs fresh_data
  d=$s/data; mkdir -p "$d"/{data,config,state,storage,home,synth,amp,aichat}
  fresh=(TMPDIR="$s/tmp" XDG_DATA_HOME="$d/data" XDG_CONFIG_HOME="$d/config" XDG_STATE_HOME="$d/state" MAKEPAD_STORAGE_DIR="$d/storage"
    MAKEPAD_TEST_HOME="$d/home" SYNTH_DATA_DIR="$d/synth" AMP_DATA_DIR="$d/amp" MAKEPAD_AICHAT_DIR="$d/aichat")
  if [ -n "$PRESENT_WARM" ]; then  # fast/hot: the node's one warm JIT cache (the tree's; keyed by the loader build id)
    (cd "$dir" && exec setsid env "${fresh[@]}" ${PRESENT_JOBS:+RELAX_JOBS=$PRESENT_JOBS MAKEPAD_CPU_CORES=$PRESENT_JOBS} MAKEPAD_HIDE_WINDOWS=1 MAKEPAD_MUTE=1 MAKEPAD_TRACE=startup $B run --report-to $s/report "$@" -- --remote > $s/out.log 2>&1) &
  else  # full: cold, from a fresh home
    rh=$s/home
    (cd "$dir" && exec setsid env "${fresh[@]}" RELAX_HOME=$rh RELAX_CACHE_DIR=$rh/cache \
      MAKEPAD_HIDE_WINDOWS=1 MAKEPAD_MUTE=1 MAKEPAD_TRACE=startup $B run --report-to $s/report "$@" -- --remote > $s/out.log 2>&1) &
  fi
  pid=$!
  local stop_why=""
  for i in $(seq 1 $(( ${PRESENT_WAIT:-120} * 2 ))); do
    if [ -n "${DEVHUB_TOLD:-}" ] && declare -F told_stop >/dev/null && stop_why=$(told_stop "${unit:-present $name}"); then break; fi
    grep -q present $s/report 2>/dev/null && break
    kill -0 $pid 2>/dev/null || break
    # a JIT compile error or panic before the first frame fails the present now, not after the wait
    [ -n "$(settle_errors "$s")" ] && break
    sleep 0.5
  done
  # the settle window: the first frame comes before the app's worker threads do their work (Fab's model thread
  # panicked 6.4 s after a passing present), so the app lives on until the JIT is idle (two quiet looks in a row)
  # or SETTLE s (15); a panic (parked or not), a JIT compile error or an exit in that window fails the present
  # hot waits the full settle window
  settled=""
  if [ -z "$stop_why" ] && grep -q present $s/report 2>/dev/null; then
    app=$(pgrep -P $pid | head -1)  # the JIT under cargo run: the app's own pid, for inspect
    t0=$(date +%s); idle=0
    while [ $(( $(date +%s) - t0 )) -lt ${SETTLE:-15} ] && { [ "$mode" = hot ] || [ $idle -lt 2 ]; } && kill -0 $pid 2>/dev/null; do
      if [ -n "${DEVHUB_TOLD:-}" ] && declare -F told_stop >/dev/null && stop_why=$(told_stop "${unit:-present $name}"); then break; fi
      if [ "$mode" = hot ]; then sleep 0.5
      elif [ -n "$app" ] && $B inspect $app jit ms=500 2>/dev/null | grep -q '^idle'; then idle=$((idle + 1)); else idle=0; sleep 0.5; fi
    done
    kill -0 $pid 2>/dev/null || settled="exited during the settle window"
    bad=$(settle_errors "$s")
    [ -n "$bad" ] && settled="$settled${settled:+; }$bad"
  fi
  if [ -n "$stop_why" ] && kill -0 "$pid" 2>/dev/null; then
    # The present has its own session. Use the unit watch's capture before ending that session.
    HUNG_LOOK=1 B=$B BUSY_UNIT="${unit:-present $name}" bash "$here/unit_watch.sh" "$pid" "$s/out.log"
    kill -KILL -- "-$pid" 2>/dev/null
    wait "$pid" 2>/dev/null
    local capture="present-$name.hung"
    if cp "$s/out.log.hung" "$log/$capture"; then
      echo "HUNG: $stop_why; its stacks: $capture in the run's kept logs"
      stage_manifest --kind unit --unit "${unit:-present $name}" "$capture"
      echo "GATEOUT ${unit:-present $name} :: $capture"
    else
      echo "HUNG: $stop_why; its watch could not keep its capture"
    fi
    present_keep
    stopped_by_hand=1; fail="$fail $name-present"; return 1
  fi
  kill -0 $pid 2>/dev/null && kill $pid
  local status=0
  wait "$pid" 2>/dev/null || status=$?
  bad=$(settle_errors "$s")
  n=$(grep -cx present $s/report 2>/dev/null)
  echo "$name present: $n${settled:+ (settle: $settled)}"
  [ "$n" = 1 ] || { fail="$fail $name-present"; echo "$name: no present ${bad:+(failed before its first frame: $bad)}${bad:-within ${PRESENT_WAIT:-120} s}; its last log lines:"; tail -30 "$s/out.log"; present_keep; return 1; }
  [ -z "$settled" ] || { fail="$fail $name-settle"; echo "$name: failed in the settle window after its first frame; its last log lines:"; tail -30 "$s/out.log"; present_keep; return 1; }
  # the app check's verdict can come after the first frame (it runs beside the app; the run's end waits for it):
  # its errors are the report's error records, read after the child ended (11-24)
  local late
  late=$(grep -m3 $'^error\t' "$s/report" 2>/dev/null | cut -f2- | cut -c1-200 | paste -sd ';' -)
  [ -z "$late" ] || { fail="$fail $name-check"; echo "$name: the app check failed after the first frame (exit $status): $late; its last log lines:"; tail -30 "$s/out.log"; present_keep; return 1; }
}
# A failed present's report and session logs from this launch's private temp directory.
present_keep() {
  [ -n "${DEVHUB_KEEP:-}" ] || return 0
  local keep_run=${run_dir:-${log##*/}} keep_helper=${KEEP_LOGS:-${here:-tools/run/fixture}/keep_logs.sh}
  local k=$log/present-$name f copied=""
  rm -rf -- "$k" && mkdir -p -- "$k" || return 1
  for f in "$s/out.log" "$s/report" "$s/tmp"/relax-session-*.log; do
    [ -f "$f" ] && [ ! -L "$f" ] || continue
    cp -p -- "$f" "$k/" || return 1
    case "$f" in "$s/tmp/"*) copied=1;; esac
  done
  bash "$keep_helper" "$k" "$keep_run" "present-$name" || return 1
  echo "$name: its logs are kept in the lease's keep dir as $keep_run/present-$name/${copied:+ (with its Relax session log)}"
}
settle_errors() { bash tools/run/fixture/settle_errors.sh "$1"; } # the run's panics and JIT compile errors, one line (settle_errors.sh)
step_present_calc() { as_step present calc . makepad-app-calculator --no-default-features --features standalone; }
step_present_stage() { as_step present stage apps/commercial makepad-stage; }
step_diff() { # the package programs build into the lease's warm target ($T), not a cold <tree>/target per gate
  # every O3 build here checks its passes' code against what they were given (verify_sem.rs); DIFF_VERIFY_SEM=0 leaves it out
  # verify-tip passes VERIFY_BASE (the last verified tip): the diff programs test the JIT (libs/relax, tools/run,
  # platform) against rustc and the package programs' crates; no change there since the base: nothing to diff
  if [ "${DIFF_SCOPE:-all}" = affected ] && [ -n "${VERIFY_BASE:-}" ] && git cat-file -e "$VERIFY_BASE^{commit}" 2>/dev/null \
    && git diff --quiet "$VERIFY_BASE" HEAD -- libs/relax tools/run platform \
    && { [ -z "${VERIFY_CBASE:-}" ] || git -C apps/commercial diff --quiet "$VERIFY_CBASE" HEAD -- relax_tests; }; then
    echo "diff: skipped (no Relax, platform or diff-program change since ${VERIFY_BASE:0:10}; the nightly run diffs all)"; sum="$sum diff:skipped"; return 0
  fi
  DIFF_JOBS=${DIFF_JOBS:-${RELAX_JOBS:-8}} DIFF_PKG_TARGET=${DIFF_PKG_TARGET:-$T} DIFF_CARGO_JOBS=${DIFF_CARGO_JOBS:-${CARGO_BUILD_JOBS:-8}} DIFF_TIERS="o1 base o2 o3 counted" DIFF_CACHE=${X64_GATE_DIFF_CACHE:-$HOME/devhub/cache/diff_fast} DIFF_VERIFY_SEM=${DIFF_VERIFY_SEM:-1} tools/run/fixture/diff_fast.sh > "$log/diff" 2>&1
  local code=$?
  df=$(tail -1 "$log/diff")
  # the program count is part of the verdict (files + package programs): a gate that ran fewer says why
  grep '^diff programs:\|^verify_sem: total ' "$log/diff"; echo "$df"
  [ $code = 0 ] || { step_fail diff_fast; grep -v '^diff \(tiers\|programs\):' "$log/diff" | tail -25 | cut -c1-240; }
  sum="$sum $df"
}
step_jit_suites() { # library test suites under the JIT, which pass under rustc: a JIT disagreement shows as a failing
  # test (csg_brep 2026-11-01: a pattern let without an initializer and an x64 imm32 truncation broke its fillets,
  # silently, with every other leg green). JIT_SUITES="<package> ..." overrides the list.
  local suite_status started verdict
  for p in $( { printf '%s\n' $JIT_SUITES; sed -n 's/^suite //p' "$log/affected" 2>/dev/null; } | sort -u ); do
    if [ "$mode" = fast ] && proven "suite $p"; then
      echo "jit suite $p: proven"; unit_line proven "suite $p"; continue
    fi
    started=$SECONDS
    if [ "$mode" = fast ]; then
      gate_mark "GATESTART suite $p $(date +%s)"
      busy_unit="suite $p" watched "$log/suite-$p" $B test "$p" $TP; suite_status=$?
      gate_mark "GATEEND suite $p"
      if watch_hung "$log/suite-$p" "suite $p"; then fail="$fail jit-suite:$p"; unit_line fail "suite $p"; continue; fi
    else
      $B test "$p" $TP > "$log/suite-$p" 2>&1; suite_status=$?
    fi
    verdict=$(awk -v status="$suite_status" -v seconds="$((SECONDS - started))" '
      !err && (/^error(:|\[)/ || /:[0-9]+:[0-9]+: (error|E[0-9]+)/) { err = $0 }
      /^test result:/ {
        binaries++
        if ($3 == "ok." && $4 ~ /^[0-9]+$/ && $5 ~ /^passed;?$/) passed += $4
        else if (!bad) bad = $0
      }
      END {
        noun = binaries == 1 ? "binary" : "binaries"
        if (!binaries) printf "no result (%s)", (err ? err : "exit " status)
        else if (bad) print bad
        else if (status != 0) printf "exit %d after %d ok %s", status, binaries, noun
        else if (!passed) print "ran no tests"
        else printf "ok. %d passed in %d %s (%ds)", passed, binaries, noun, seconds
      }' "$log/suite-$p") || verdict="could not read suite results"
    echo "jit suite $p: $verdict"
    case "$verdict" in
      "ok. "*) if [ "$mode" = fast ]; then unit_line ok "suite $p"; fi;;
      *) test_failures "$log/suite-$p"
         if [ "$mode" = fast ]; then fail="$fail jit-suite:$p"; unit_line fail "suite $p"; else step_fail "jit-suite:$p"; fi;;
    esac
  done
}
step_x64_tests() { # SAFE1: every relax-backend / relax-codegen test on x64
  CARGO_INCREMENTAL=0 cargo test --release -p relax-backend -p relax-codegen --no-fail-fast -j${CARGO_BUILD_JOBS:-8} > "$log/xtest" 2>&1
  bad=$(sed -n 's/^test \(.*\) \.\.\. FAILED$/\1/p' "$log/xtest" | sort -u)
  bad=$(printf '%s' "$bad" | tr '\n' ' ')
  [ -n "$bad" ] && step_fail x64-tests "x64-tests:[$bad]"
  grep -qE '^error(\[|:)' "$log/xtest" && step_fail x64-test-build
}
step_fuzz() { # SAFE3: the tier fuzzer (codegen/tests/fuzz_tiers.rs, +checkra fatal). Fixed seeds BLOCK; a clock-seeded
  # random batch NEVER blocks (its disagreements print as FUZZ-NEW <seed> for triage: FUZZ_REDUCE=<seed> shrinks one)
  [ -f libs/relax/codegen/tests/fuzz_tiers.rs ] || return 0
  # the two batches run at once (each is one single-threaded test; the build is shared: the second waits on cargo's lock)
  first=$(( $(date +%s) % 1000000000 + 1000000 ))
  CARGO_INCREMENTAL=0 cargo test --release -p relax-codegen --test fuzz_tiers -j${CARGO_BUILD_JOBS:-8} --no-run > "$log/fuzzb" 2>&1
  FUZZ_N=${FUZZ_RANDOM:-500} FUZZ_FIRST=$first CARGO_INCREMENTAL=0 cargo test --release -p relax-codegen --test fuzz_tiers -j${CARGO_BUILD_JOBS:-8} random -- --nocapture > "$log/fuzzr" 2>&1 &
  fzr=$!
  ffirst=$(( 1 + (0x$(git rev-parse --short=7 HEAD) % 4) * ${FUZZ_FIXED:-500} ))
  FUZZ_N=${FUZZ_FIXED:-500} FUZZ_FIRST=$ffirst CARGO_INCREMENTAL=0 cargo test --release -p relax-codegen --test fuzz_tiers -j${CARGO_BUILD_JOBS:-8} -- --nocapture > "$log/fuzz" 2>&1
  wait $fzr
  fz=$(grep -E '^fuzz: [0-9]+ programs' "$log/fuzz" | tail -1)
  if grep -qE '^test result: ok' "$log/fuzz"; then echo "fuzz fixed: $fz"; else
    echo "fuzz fixed FAILED: $fz"; grep -E '^fuzz: seed|panicked' "$log/fuzz" | cut -c1-240 | head -8; step_fail fuzz-fixed; fi
  grep -E '^fuzz: seed' "$log/fuzzr" | sed 's/^fuzz: seed /FUZZ-NEW /' | cut -c1-240 | head -8
  echo "fuzz random (first=$first, never blocks): $(grep -E '^fuzz: [0-9]+ programs' "$log/fuzzr" | tail -1)"
  sum="$sum fuzz:${fz#fuzz: }"
}
step_zone() { # THE memory leg: settle_stress.sh (MEMSAFE: settles + settle rebuilds under ZAP + JOB_CHECK); zone_swap.sh on trees before rc-memb
  if [ -x tools/run/fixture/settle_stress.sh ]; then
    zs=$(GATE_KEEP_RUN_DIR="$run_dir" PACKAGES=makepad-app-calculator WAIT=150 tools/run/fixture/settle_stress.sh 2>&1 | tee "$log/settle-stress" | grep '^settle_stress: ')
    # (a line per run of the package, on each code backend: all of them pass)
    echo "${zs:=settle_stress: FAIL: it printed no result}"; echo "$zs" | grep -q FAIL && step_fail settle_stress
  else
    zs=$(tools/run/fixture/zone_swap.sh 2>&1 | tee "$log/zone-swap" | tail -1)
    echo "zone_swap: $zs"; echo "$zs" | grep -q FAIL && step_fail zone_swap
  fi
}
said() { # said <ok prefix> <cut> <lines> [fixture-dir] [keep-subdir]
  if [ "$(printf '%s\n' "$3" | tail -1 | cut -c1-${#1})" = "$1" ]; then
    printf '%s\n' "$3" | cut -c1-"$2"
    [ -z "${4:-}" ] || rm -rf -- "$4"
    return 0
  fi
  printf '%s\n' "$3"
  if [ -n "${4:-}" ] && [ -n "${5:-}" ]; then
    bash "$KEEP_LOGS" "$4" "$run_dir" "$5"
    rm -rf -- "$4"
  fi
  return 1
}
step_warm_app_edit() { # JITCOLD2: a new item in an app file recompiles what names it, not the app (Sandbox: cold,
  # warm, then a new pub fn appended to one of its files; at most 480 first compiles, and after the present main's
  # lazy work at most the script's bars: cache loads and first compiles, counts that do not grow with box load).
  # MAX 480 (the script's default 400): the warm first-compile count grew with the app (observed
  # 400-405 across unrelated branches on 2026-10-30)
  [ -d apps/commercial/sandbox ] || { echo "warm_after_app_edit: skipped (no apps/commercial)"; known_said="$known_said warm_after_app_edit "; return 0; }
  local fx=$log/fixture-warm-after-app-edit
  mkdir -p -- "$fx" || return 1
  wa=$(GATE_FIXTURE_LOGS="$fx" WAIT=300 MAX=480 STEPS="item graph" tools/run/fixture/warm_after_app_edit.sh 2>&1 | tee "$log/warm-after-app-edit" | tail -1)
  said "warm_after_app_edit: OK" 600 "$wa" "$fx" "fixture-warm-after-app-edit" || step_fail warm_after_app_edit
  sum="$sum warm_app_edit:$(echo "$wa" | sed -n 's/.*\[item\][^]]*compiled \([0-9]*\) first.*/\1/p')"
}
step_warm_zero() { # JITLOOP-B: after one normal session the next Calculator launch shows no JIT spinner and no UI
  # block >= 100 ms (first compiles of never-run code are reported, not failed); Sandbox + Play stays a lane measurement
  local fx=$log/fixture-warm-zero
  mkdir -p -- "$fx" || return 1
  wz=$(GATE_FIXTURE_LOGS="$fx" WAIT=200 tools/run/fixture/warm_zero.sh 2>&1 | tee "$log/warm-zero" | tail -1)
  said "warm_zero: OK" 400 "$wz" "$fx" "fixture-warm-zero" || step_fail warm_zero
  sum="$sum warm_zero:$(echo "$wz" | sed -n 's/.*warm: spinner \([0-9]*\), UI blocked max \([0-9]*\) ms.*/spinner\1.max\2ms/p')"
}
step_inspect_cold() { # JITDEADLOCK: inspect static/eval/locals in a loop during a cold Calculator start answer or bail,
  # and the app still presents with no long UI block (an inspect `static` during a cold start froze the app)
  local fx=$log/fixture-inspect-cold
  mkdir -p -- "$fx" || return 1
  ic=$(GATE_FIXTURE_LOGS="$fx" CLIENTS=1 ROUNDS=1 WAIT=150 tools/run/fixture/inspect_cold.sh 2>&1 | tee "$log/inspect-cold" | tail -3)
  said "inspect_cold: OK" 400 "$ic" "$fx" "fixture-inspect-cold" || step_fail inspect_cold
}
step_warm_hal() { # JITCOLD: a body-only HAL edit (a provided crate: the loader rebuilds) keeps the stored builds
  local fx=$log/fixture-warm-after-hal
  mkdir -p -- "$fx" || return 1
  wh=$(GATE_FIXTURE_LOGS="$fx" WAIT=200 BUILD="cargo build --profile host -p makepad-run -p makepad-remote --bin makepad --bin makepad-launcher --bin makepad-remote -j${CARGO_BUILD_JOBS:-8}" tools/run/fixture/warm_after_hal.sh 2>&1 | tee "$log/warm-after-hal" | tail -1)
  said "warm_after_hal: OK" 400 "$wh" "$fx" "fixture-warm-after-hal" || step_fail warm_after_hal
}
step_relaunch() { # JITRELAUNCH: `session relaunch` 5x in place: the app stays alive and shows a new first frame
  # after every relaunch, with the window kept, state handed over, and no crash or fault line
  local fx=$log/fixture-relaunch
  mkdir -p -- "$fx" || return 1
  rl=$(GATE_FIXTURE_LOGS="$fx" WAIT=200 tools/run/fixture/relaunch.sh 2>&1 | tee "$log/relaunch" | tail -1)
  said "relaunch: OK" 400 "$rl" "$fx" "fixture-relaunch" || step_fail relaunch
}
step_boundary() { # JITPROV: the smoke apps and the WM reach provided crates only through their ops (`makepad check --boundary
  # all`: every body a run of the app compiles, from its main; a provided crate's static or rustc-laid field read from
  # JIT-compiled code is a violation, caught here instead of at a user's first start)
  bd=$(RUNS=0 SWEEP_OUT="$log/sweep" bash tools/run/fixture/provided_sweep.sh 2>&1); printf '%s\n' "$bd" > "$log/boundary"
  echo "$bd" | grep -E "^audit |^provided_sweep" | cut -c1-200
  echo "$bd" | grep -q "^provided_sweep: ok" || { step_fail boundary; echo "$bd" | grep -A1 "^violation" | head -20 | cut -c1-300; }
}
# full-a + full-b + full-t = full; the jitlegs run A and B on pool boxes, each building, balanced on the measured step
# times (a pool box, 2026-10-30: A ~460 s, B ~370 s with the build; full in series ~930 s; T took ~160 s of A's and
# ~160 s of B's, 11-05)
STEPS_FULL="step_x64_tests step_fuzz step_checks step_boundary step_present_calc step_present_stage step_warm_zero step_warm_hal step_warm_app_edit step_inspect_cold step_relaunch step_rt_lock_copies step_diff step_jit_suites step_zone"
STEPS_A="step_x64_tests step_fuzz step_checks step_present_calc step_present_stage"
STEPS_B="step_boundary step_diff step_jit_suites step_zone"
# the verdicts that are times (a JIT spinner, first compiles in a frame, UI blocked ms, first frames, a real-time thread's
# longest call): only a box of their own says them.
# Beside 8 other leases (32-44 of a 32-core pool box's cores granted) full-a's warm_after_app_edit failed with every
# session twice as slow, and passed 3 times on quiet boxes (11-05). The jitlegs `warm` leg runs them timed: a bench
# box, exclusive.
STEPS_T="step_warm_app_edit step_warm_zero step_warm_hal step_inspect_cold step_relaunch step_rt_lock_copies"
timed() { # timed <step fn>: runs it and prints "STEP <name> <s> s [start-end]" (the gate's wall-time breakdown)
  t=$(date +%s); t0=$(date +%T); "$1"; r=$?; known_pass "${1#step_}"; echo "STEP ${1#step_} $(( $(date +%s) - t )) s [$t0-$(date +%T)]"; return $r
}
# ---- fast ----
step_jit() { # the JIT binary of this tree: the one this box built before from exactly its inputs (the hub names it:
  # MAKEPAD_LOADER, libs/devhub/src/lease/loaders.rs), else built here and kept (0 warnings)
  if [ -x "${MAKEPAD_LOADER:-}" ]; then
    B=$MAKEPAD_LOADER; echo "jit: kept ${MAKEPAD_LOADER##*-}"
    # built by its lease's jit step just before (a testrun's: libs/devhub/src/lease/exec.rs gate_testrun), whose
    # log it names: 0 warnings, as loader_build.sh holds its own build to
    if [ -f "${MAKEPAD_LOADER_LOG:-}" ]; then
      said='^([^ :]+:[0-9]+:[0-9]+: )?(warning|error)'
      if grep -E "$said" "$MAKEPAD_LOADER_LOG" | grep -qv sandbox; then
        step_fail build; grep -E "$said" "$MAKEPAD_LOADER_LOG" | grep -v sandbox | head -20; echo "LOADER-FAIL warnings"; return 1
      fi
    fi
    return 0
  fi
  watched_step jit "$log/jit" bash tools/run/fixture/loader_build.sh || { [ -s "$log/jit.hung" ] || step_fail build; cat "$log/jit"; return 1; }
  grep -v '^LOADER-OK' "$log/jit"
}
# RELAX_WARM_STRICT's gate (a JIT change): one program run cold, then warm twice, on one fresh disk cache under
# RELAX_WARM_STRICT=1; every run exits 0 with its result line (cache_warm_iter_end). A validated warm start that
# misses code a prior run of its cache recorded fails its run (relax_codegen::warm::strict_code). A few seconds.
WARM_STRICT_UNIT="warm cache_warm_iter_end"
step_warm_strict() {
  if proven "$WARM_STRICT_UNIT"; then echo "warm strict: proven"; unit_line proven "$WARM_STRICT_UNIT"; return 0; fi
  local bin=${MAKEPAD_LOADER:-$T/host/makepad}
  [ -x "$bin" ] || { echo "warm strict: no Relax binary at $bin"; fail="$fail warm-strict"; unit_line fail "$WARM_STRICT_UNIT"; return 1; }
  gate_mark "GATESTART $WARM_STRICT_UNIT $(date +%s)"
  busy_unit=$WARM_STRICT_UNIT watched "$log/warm-strict" bash libs/relax/compiler/tests/cache_warm_iter_end/run.sh "$bin"; code=$?
  gate_mark "GATEEND $WARM_STRICT_UNIT"
  if watch_hung "$log/warm-strict" "$WARM_STRICT_UNIT"; then fail="$fail warm-strict"; unit_line fail "$WARM_STRICT_UNIT"; return 1; fi
  tail -3 "$log/warm-strict" | cut -c1-400
  if [ "$code" = 0 ]; then unit_line ok "$WARM_STRICT_UNIT"; else fail="$fail warm-strict"; unit_line fail "$WARM_STRICT_UNIT"; return 1; fi
}
step_devhub() { # devhub's own binary when the bucket diff touches it (0 warnings)
  grep -qx 'devhub yes' "$log/affected" || return 0
  if proven "devhub makepad-devhub"; then echo "devhub: proven"; unit_line proven "devhub makepad-devhub"; return 0; fi
  CARGO_INCREMENTAL=0 cargo build --profile host -p makepad-devhub --bin makepad-devhub -j${CARGO_BUILD_JOBS:-8} > "$log/devhub" 2>&1 || { fail="$fail devhub-build"; tail -20 "$log/devhub"; unit_line fail "devhub makepad-devhub"; return 1; }
  if grep -E "^(warning|error)" "$log/devhub" | grep -qv sandbox; then grep -E "^(warning|error)" "$log/devhub" | grep -v sandbox | head -20; fail="$fail devhub-warnings"; unit_line fail "devhub makepad-devhub"; return 1; fi
  # and its tests: the master restarts into this code, a break there stops the orchestration
  $B test makepad-devhub $TP --lib > "$log/devhub-test" 2>&1 || { fail="$fail devhub-tests"; test_failures "$log/devhub-test"; stage_manifest --kind unit --unit "devhub makepad-devhub" devhub-test; echo "GATEOUT devhub makepad-devhub :: devhub-test"; unit_line fail "devhub makepad-devhub"; return 1; }
  grep -E "^test result" "$log/devhub-test" | head -2
  # the build a phone's JIT host embeds (no checkout: tools/run/android_host)
  $B test makepad-devhub $TP --lib --no-default-features > "$log/devhub-test-bare" 2>&1 || { fail="$fail devhub-tests-no-checkout"; test_failures "$log/devhub-test-bare"; stage_manifest --kind unit --unit "devhub makepad-devhub" devhub-test-bare; echo "GATEOUT devhub makepad-devhub :: devhub-test-bare"; unit_line fail "devhub makepad-devhub"; return 1; }
  grep -E "^test result" "$log/devhub-test-bare" | head -1
  unit_line ok "devhub makepad-devhub"
}
step_affected() {
  watched_step affected "$log/affected" bash -c 'exec python3 -I tools/run/fixture/affected.py "$1" "$2" 2>"$3"' _ "$QBASE" "$QCBASE" "$log/affected.err" || {
    [ -s "$log/affected.hung" ] || step_fail affected; tail -5 "$log/affected.err"; return 1
  }
  sed -n 's/^gone //p' "$log/affected" | while read -r unit; do unit_line gone "$unit"; done
  grep '^why' "$log/affected"; sum="$sum $(grep -c '^check' "$log/affected") checks $(grep -c '^boundary' "$log/affected") boundary audits $(grep -c '^present' "$log/affected") presents $(grep -c '^cargo' "$log/affected") cargo checks $(grep -c '^tests' "$log/affected") test checks"
  return 0
}
# reap_one: waits for one of at_once's runs still going (`running`: its unit by pid) to end, takes it off and says
# so (GATEEND <unit>). Their pids alone: bash keeps an ended job's status and a `wait -n` given its pid again
# returns at once, so the throttle, given every pid it had started, spun a core through each gate's whole run (the
# fast gate's checks, the tests shards' units: 39 sleeps in 20 min, 11-07). A wait that names no pid: none of them
# is a job of this shell, none runs.
reap_one() {
  local reaped="" p
  wait -n -p reaped "${!running[@]}" 2>/dev/null
  if [ -n "$reaped" ]; then set -- "$reaped"; else set -- "${!running[@]}"; fi
  for p; do echo "GATEEND ${running[$p]}"; unset "running[$p]" "taken[$p]"; done
}
# slots_used: the slots at_once's runs still going take (`taken`: each one's by pid, one where none is said)
slots_used() {
  local n=0 p
  for p in "${!running[@]}"; do n=$((n + ${taken[$p]:-1})); done
  echo "$n"
}
# fast: the affected apps' checks and presents all at once on this one warm box, on its one JIT cache; each in its
# own subshell, so its output and failures are gathered here in affected.py's order
# Each run's start and end are said live (GATESTART <unit> <epoch s>, GATEEND <unit>), beside the runs' own output,
# which comes once they all ended: the master's check-in lists a unit running far over its last measure (bucket.rs
# slow_units). A test that hung busy (a stalled GStreamer pipeline polled at 4 % of a core) is no HUNG, and held
# its shard 73 min with nothing said (11-07). A run's fd 4 is this live output: its unit watch says a stall there
# (GATEBUSY, unit_watch_body.sh), which the check-in lists with its sample.
# A line is taken once a run's slot is free: from the file, or from a next fn (into `f`, false at the end: the
# tests run's queue, next_told). A slots fn gives the line's slot count (`w`) and threads (`unit_jobs`, empty for
# the slot's TEST_JOBS). Keep the dealt line in `f` while an app unit waits for its second slot (unit_slots).
at_once() { # at_once <fn> <lines file> [at most N] [next fn] [slots fn]: runs `<fn> <fields of a line>` per line in parallel
  i=0; local max=${3:-0} next=${4:-next_line} slots=${5:-} running=() taken=() outs=() o f lines n_line=0 free w unit_jobs
  mapfile -t lines < "$2"
  while :; do
    while [ "$max" -gt 0 ] && [ "$(slots_used)" -ge "$max" ]; do reap_one; done
    "$next" || break
    i=$((i + 1))
    w=1; unit_jobs=""
    if [ -n "$slots" ] && [ "$max" -gt 0 ]; then
      free=$((max - $(slots_used)))
      "$slots" "$free"
      while [ "$w" -gt "$free" ] && [ "${#running[@]}" -gt 0 ]; do
        reap_one
        free=$((max - $(slots_used)))
      done
    fi
    # each run's files by its step and package (qunit-4-makepad-widgets.out): numbered alone, the presents' runs
    # wrote over the checks' par-N files, and a failed check's output was gone from the kept logs (11-05)
    o="$log/${1%_one}-$i-${f[1]}"; outs+=("$o")
    # both files open here: present's own `for i` loop changed $i inside the subshell, so its failures
    # went to another run's .fail and the verdict passed with GATEUNIT fail lines
    ( fail=""; [ -z "$unit_jobs" ] || TEST_JOBS=$unit_jobs; "$1" "${f[@]}" 3>&-; printf '%s' "$fail" >&3 ) 4>&1 > "$o.out" 2>&1 3> "$o.fail" &
    running[$!]=$(unit_of "${f[@]}"); taken[$!]=$w
    echo "GATESTART ${running[$!]} $(date +%s)"
  done
  # only its own: a bare wait also reaped the depcheck running beside it, whose `wait` then found no
  # child (11-03)
  while [ "${#running[@]}" -gt 0 ]; do reap_one; done
  for o in "${outs[@]}"; do
    cat "$o.out"; fail="$fail$(cat "$o.fail" 2>/dev/null)"
  done
}
next_line() { # at_once's next line of its file
  [ "$n_line" -lt "${#lines[@]}" ] || return 1
  read -r -a f <<< "${lines[n_line]}"; n_line=$((n_line + 1))
}
filter_units() {
  local unit f
  : > "$2"
  while read -r -a f; do
    unit=$(unit_of "${f[@]}")
    if proven "$unit"; then echo "q$1 ${f[1]}: proven"; unit_line proven "$unit"
    else printf '%s\n' "${f[*]}" >> "$2"; fi
  done < <(grep "^$1 " "$log/affected")
}
# a unit that fails says the command that shows it alone (GATEREPRO), for the lane to run
qcheck_one() {
  local unit=$(unit_of "$@") check_out="$o.full"
  check_pkg "$2" "$2" "$3" "${@:4}"
  [ -z "$fail" ] && { unit_line ok "$unit"; return; }
  if [ -s "$check_out.hung" ]; then unit_line fail "$unit"; return; fi
  # its whole stream beside at_once's output file of it, which the bucket keeps under the lease (GATEOUT:
  # `devhub job result L<id>`) and its red points at
  [ -z "${o:-}" ] || { printf '%s\n' "$full" > "$o.full"; stage_manifest --kind unit --unit "$unit" "${o##*/}.full"; echo "GATEOUT $unit :: ${o##*/}.full"; }
  echo "GATEREPRO $unit :: cd $3 && makepad check${4:+ ${*:4}} $2"; unit_line fail "$unit"
}
# a boundary audit (affected.py `boundary` lines): `makepad check --boundary all <app>` lowers every body a run of the
# app compiles, from its main, and fails on each provided crate's static or rustc-laid field that JIT-compiled code
# reaches, which the app would meet at its first call there. Its red shows each violation with the way in (its
# `violation` and `reached` lines) and each failed option entry (an `Option<T>` of a provided crate whose T no
# `option_layouts!` lists: its row says where to add it); 8-67 s an app on a pool box's lease (the jitlegs'
# step_boundary, 11-23). Counted as violations alone, seven apps' audits said "exit 1, 0 violation(s)" over a
# failed option entry and showed only their vm-struct table (11-26); the line says what failed
# ([`boundary_why`]).
BOUNDARY_ROWS='^(violation|option-entry)[[:space:]]+FAIL'
# why a boundary audit exits non-zero, counted and named in one line, so a red always says why: an
# audited crate's violations (crate, body) and its failed option entries (crate, `Option<T>`), the first
# three of each (another provided crate's `violation other` rows are listed, never failed); with no such
# row, how it ended (a signal, its first error line, else its last line). Its twins: mac_tests.sh audit, provided_sweep.sh.
boundary_why() { # boundary_why <its exit> < its output
  awk -F'\t' -v rc="$1" '
    $1 == "violation" && $2 == "FAIL" { if (++v <= 3) vn = vn (v > 1 ? "; " : "") $3 " " substr($4, 1, 100) }
    $1 == "option-entry" && $2 == "FAIL" { if (++o <= 3) on = on (o > 1 ? "; " : "") $3 " " $4 }
    (/^(relax|error)(:|\[)/ || /panicked at/) && err == "" { err = substr($0, 1, 200) }
    /[^ ]/ { last = substr($0, 1, 200) }
    END {
      if (v) s = v " violation(s) (" vn (v > 3 ? "; ..." : "") ")"
      if (o) s = s (s ? ", " : "") o " failed option entr" (o == 1 ? "y" : "ies") " (" on (o > 3 ? "; ..." : "") ")"
      if (s == "") s = "no failing row; " (rc > 128 ? "killed by signal " rc - 128 : "it ended") ": " (err != "" ? err : last)
      print s
    }'
}
qboundary_one() {
  local unit=$(unit_of "$@") out rc why=""
  (cd "$3" && busy_unit=$unit watched "$o.full" env ${CHECK_JOBS:+RELAX_JOBS=$CHECK_JOBS MAKEPAD_CPU_CORES=$CHECK_JOBS} $B check --boundary all "$2"); rc=$?
  if watch_hung "$o.full" "$unit"; then fail="$fail $2-boundary"; unit_line fail "$unit"; return; fi
  out=$(< "$o.full")
  [ "$rc" = 0 ] || why=": $(printf '%s\n' "$out" | boundary_why "$rc")"
  echo "boundary $2: exit $rc$why, $(echo "$out" | grep -m1 '^# lowered' | cut -c3-)"
  [ "$rc" = 0 ] && { unit_line ok "$unit"; return; }
  # an audit that stopped before its rows (a crash, a JIT's exit): its stream's end, where a run says why
  if echo "$out" | grep -qE "$BOUNDARY_ROWS"; then echo "$out" | grep -E -A1 "$BOUNDARY_ROWS" | cut -c1-600 | head -40
  else echo "$out" | grep -vE '^ *$' | tail -40; fi
  [ -z "${o:-}" ] || { printf '%s\n' "$out" > "$o.full"; stage_manifest --kind unit --unit "$unit" "${o##*/}.full"; echo "GATEOUT $unit :: ${o##*/}.full"; }
  echo "GATEREPRO $unit :: cd $3 && makepad check --boundary all $2"; fail="$fail $2-boundary"; unit_line fail "$unit"
}
qunit_one() { "q$1_one" "$@"; } # a check or a boundary line (step_qcheck runs both in one pool)
qpresent_one() {
  local unit=$(unit_of "$@") red="" stopped_by_hand=""
  pkg=$2; dir=$3; shift 3
  if [ -z "${rerun:-}" ]; then present "$pkg" "$dir" "$pkg" "$@"
  else
    present "$pkg" "$dir" "$pkg" "$@" > "$o.red" 2>&1
    if [ -z "$fail" ] || [ -n "$stopped_by_hand" ]; then cat "$o.red"
    else
      red=$fail fail=""
      echo "$unit: red (${red# }): it runs once more on this box at this tip before anyone is named"
      sed 's/^/  its first run: /' "$o.red"
      # (its first run's files aside: the rerun starts from a fresh home and an empty report)
      mv "$log/hrun-$pkg" "$log/hrun-$pkg-red"
      if [ -n "${DEVHUB_KEEP:-}" ] && [ -d "$DEVHUB_KEEP/$run_dir/present-$pkg" ] &&
          [ ! -L "$DEVHUB_KEEP/$run_dir/present-$pkg" ] && [ ! -L "$DEVHUB_KEEP/$run_dir/present-$pkg-red" ]; then
        mv -- "$DEVHUB_KEEP/$run_dir/present-$pkg" "$DEVHUB_KEEP/$run_dir/present-$pkg-red"
      fi
      present "$pkg" "$dir" "$pkg" "$@"
      [ -n "$fail" ] || present_keep > /dev/null  # (a flake's green run beside its red one)
      kept_out "$unit" "present-$pkg-red/out.log" "present-$pkg/out.log"
    fi
  fi
  if [ -z "$fail" ]; then [ -z "$red" ] || echo "GATEFLAKE $unit :: "; unit_line ok "$unit"
  else echo "GATEREPRO $unit :: cd $dir && makepad run $pkg${*:+ $*}"; unit_line fail "$unit"; fi
}
# kept_out <unit> <file>..: GATEOUT for the files the lease's keep dir holds of them (the bucket keeps them under its
# lease: `devhub job result L<id>`)
kept_out() {
  local unit=$1 f files=(); shift
  [ -n "${DEVHUB_KEEP:-}" ] || return 0
  for f; do
    [ -f "$DEVHUB_KEEP/$run_dir/$f" ] && [ ! -L "$DEVHUB_KEEP/$run_dir/$f" ] && files+=("$f")
  done
  if [ "${#files[@]}" -gt 0 ]; then
    manifest_now --kind unit --unit "$unit" "${files[@]}"
    echo "GATEOUT $unit :: ${files[*]}"
  fi
}
# the checks side by side on the lease's cores (RELAX_JOBS), less the depcheck's while it runs beside them:
# at most one per CHECK_CORES of them, each on CHECK_CORES threads. Four a core, each on all the lease's threads, ran
# 20 checks on 160 threads: a 16-core box at load 52.8 under a gate charged 8 cores, its hub build and a lane's run
# waiting behind it (11-06). And at most one per CHECK_GB of the box's memory available at their start: 47 at once
# peaked at 27 GB on a 30 GB box beside its WM and AI hub, and the kernel's OOM kill took the box's user services
# down with them (11-03).
step_qcheck() {
  local cores=${RELAX_JOBS:-8} avail max beside=""
  if [ -n "$depcheck" ] && kill -0 "$depcheck" 2>/dev/null; then
    cores=$(( cores - (cores + 1) / 2 )); beside=", the depcheck beside them"
  fi
  [ "$cores" -ge 1 ] || cores=1
  CHECK_JOBS=${CHECK_CORES:-2}; [ "$CHECK_JOBS" -le "$cores" ] || CHECK_JOBS=$cores
  max=$(( cores / CHECK_JOBS ))
  avail=$(awk '/^MemAvailable:/ { print int($2 / 1048576) }' /proc/meminfo 2>/dev/null)
  if [ -n "$avail" ]; then
    [ $(( avail / ${CHECK_GB:-1} )) -lt "$max" ] && max=$(( avail / ${CHECK_GB:-1} ))
  fi
  [ "$max" -ge 1 ] || max=1
  # the boundary audits beside them (their lines after the checks'), on the same slots
  local audits=0
  cat "$log/checks" > "$log/qunits"; [ ! -f "$log/boundaries" ] || { cat "$log/boundaries" >> "$log/qunits"; audits=$(grep -c . "$log/boundaries"); }
  echo "qcheck: $(grep -c . "$log/checks") checks, $audits boundary audits, at most $max at once on $CHECK_JOBS threads each$beside (${avail:-?} GB available)"
  at_once qunit_one "$log/qunits" "$max"
  CHECK_JOBS=""
}
# one cargo check of a lines file's packages (affected.py's `<word> <pkg> <dir>`), beside the JIT steps on half the
# lease's cores, niced. Its release profile has its own build directory in the node's one target: no wait on the JIT
# steps' cargo (host). A package fails when cargo could not compile it, or on a warning of its own (short-format
# lines under its directory: zero warnings); one it never reached (one it uses failed first) has no verdict.
# Each error or warning line is the package's whose directory holds its file most closely: the members package at
# apps/commercial took every Fab test's warning under its own name, and the command its name says (`cargo check
# --tests -p makepad-commercial-members`) compiles none of them (11-06). A unit that warns or fails says the command
# that shows it alone (GATEREPRO, or UNITS_REPRO and the package), for the lane to run.
# cargo_units <lines file> <LABEL> <failing step word> [cargo check args]
cargo_units() {
  local list=$1 label=$2 word=$3 f out code unit own owned repro named=0 pkgs=(); shift 3
  # a line's words after its directory go to cargo (a `tests` line's `--features=`: what its users turn on)
  while read -r -a f; do pkgs+=(-p "${f[1]}" "${f[@]:3}"); done < "$list"
  local cmd=(nice -n 10 cargo check --release --message-format short -j $(( (${RELAX_JOBS:-8} + 1) / 2 )) "$@" "${pkgs[@]}")
  if declare -F watched >/dev/null; then
    CARGO_TARGET_DIR=$T watched_step "$word" "$log/$word.check" "${cmd[@]}"; code=$?
    [ ! -s "$log/$word.check.hung" ] || return 1
    out=$(< "$log/$word.check")
  else
    out=$(CARGO_TARGET_DIR=$T "${cmd[@]}" 2>&1); code=$?
  fi
  owned=$(echo "$out" | owner_of "$list")
  while read -r -a f; do
    unit=$(unit_of "${f[@]}")
    own=$(echo "$owned" | awk -F '\t' -v p="${f[1]}" '$1 == p { sub(/^[^\t]*\t/, ""); print }')
    repro="GATEREPRO $unit :: ${UNITS_REPRO:-cargo check --release${*:+ $*} -p} ${f[1]}${f[3]:+ ${f[*]:3}}"
    if echo "$out" | grep -qF "could not compile \`${f[1]}\`" || [ -n "$own" ]; then
      # its own lines, each once (a lib's warning is said by its lib build and its test build both)
      echo "$own" | awk '!seen[$0]++' | head -40; echo "${f[1]}: cargo check failed"; echo "$repro"; unit_line fail "$unit"; fail="$fail ${f[1]}"; named=$((named + 1))
    elif [ "$code" = 0 ]; then
      unit_line ok "$unit"
    fi
  done < "$list"
  if [ "$code" != 0 ] && [ "$named" = 0 ]; then
    echo "$out" | grep -E "^(error|warning)|: (error|warning)" | head -40; fail="$fail $word"
    # why, in one line that greps: one cargo check, so the crate that stopped it fails all those below
    echo "$label-FAIL: $(echo "$out" | grep -E '^error: could not compile' | sed -E 's/^error: //; s/ due to .*//' | sort -u | paste -sd, -) stopped the one cargo check of $(grep -c . "$list") crates; first: $(echo "$out" | grep -m1 -E ': error|^error')"
    # none to blame: none of them passed, and a later diff that reaches none of them is no pass
    while read -r -a f; do unit_line fail "$(unit_of "${f[@]}")"; done < "$list"
  fi
}
# cargo's short-format error and warning lines (stdin) as `<package>\t<line>`: the package of a lines file
# (`<word> <package> <dir>`) whose directory holds the line's file most closely (`.`: the root's, below every other)
owner_of() {
  awk -v list="$1" 'BEGIN { while ((getline l < list) > 0) { split(l, f, " "); dirs[f[3]] = f[2] } }
    /^[^ :]+:[0-9]+:[0-9]+: (error|warning)/ {
      file = substr($0, 1, index($0, ":") - 1); best = ""; most = -1
      for (d in dirs) { n = (d == ".") ? 0 : length(d); if ((d == "." || index(file, d "/") == 1) && n > most) { best = d; most = n } }
      if (most >= 0) print dirs[best] "\t" $0
    }'
}
# the users of a changed crate that no other step type-checks (affected.py `cargo` lines: the other repo's, and
# this repo's with no test target that are no gate package and unchanged), their libs and bins (0 warnings)
step_depcheck() {
  [ -s "$log/cargo" ] || return 0
  cargo_units "$log/cargo" DEPCHECK cargo-check
}
# the test targets the landings reach (affected.py `tests` lines: the changed packages and their users, both repos),
# after the depcheck in its slot, on what it checked: no other step compiles a #[cfg(test)] body, and two landings
# that merged cleanly broke makepad-fab's tests unseen, a new test calling build_preview with an argument the other
# landing took away (11-05). Errors fail it, and so does a warning (zero warnings): a test target's warning was a
# WARN line, green, that no lane fixed, its origin unknown at the unit's first look (11-16); red, the bucket names
# the landing that touched its file.
# The proc-macro packages get a check of their own. A proc-macro's test build links its expansion crates for the
# target, so one check of every package unifies its users' features onto them: makepad-micro-proc-macro's
# relax-tokens (Relax's crates turn it on) swaps the token types under the rustc entry points, a build no
# `cargo test` of a macro crate makes. A landing that reached relax-lex put both in one check, and every entry
# point failed E0308 (11-13). No macro crate turns relax-tokens on itself, so a check of them alone (as their
# GATEREPRO runs it) builds them as their own `cargo test` does.
step_testcheck() {
  [ -s "$log/tests" ] || return 0
  local line dir
  : > "$log/tests-lib"; : > "$log/tests-pm"
  while read -r line; do
    dir=$(echo "$line" | awk '{print $3}')
    if grep -qE '^[[:space:]]*proc[-_]macro[[:space:]]*=[[:space:]]*true' "$dir/Cargo.toml" 2>/dev/null; then
      echo "$line" >> "$log/tests-pm"
    else
      echo "$line" >> "$log/tests-lib"
    fi
  done < "$log/tests"
  if [ -s "$log/tests-lib" ]; then cargo_units "$log/tests-lib" TESTCHECK tests-check --tests; fi
  if [ -s "$log/tests-pm" ]; then cargo_units "$log/tests-pm" TESTCHECK tests-check --tests; fi
}
# the browser build of the two crates every app stands on (`cargo check --lib --target wasm32-unknown-unknown`, no
# link) after every landing: the JIT builds the host alone, and only CI's cross shards, hours on, saw a web-only
# break. On the box's cross toolchain with CI's flags (install_xtool.sh, ci_xcheck.sh lib), 0 warnings as there. One
# unit `wasm <pkg>` each, one cargo check each: a break in widgets' own crates fails widgets alone, and the bucket
# names the landing that changed that unit's inputs.
step_wasmcheck() {
  local x=$HOME/devhub/xtool line todo=()
  for line in "wasm makepad-platform platform" "wasm makepad-widgets widgets"; do
    if proven "${line% *}"; then echo "${line% *}: proven"; unit_line proven "${line% *}"; else todo+=("$line"); fi
  done
  [ "${#todo[@]}" -gt 0 ] || return 0
  if [ ! -d "$(RUSTUP_HOME=$x/rustup CARGO_HOME=$x/cargo "$x/cargo/bin/rustc" --print sysroot 2>/dev/null)/lib/rustlib/wasm32-unknown-unknown/lib" ]; then
    echo "WASMCHECK-FAIL: this box has no wasm32 std (tools/run/fixture/install_xtool.sh)"; step_fail wasm32-std; return 1
  fi
  for line in "${todo[@]}"; do
    echo "$line" > "$log/wasm"
    RUSTUP_HOME=$x/rustup CARGO_HOME=$x/cargo PATH=$x/cargo/bin:$PATH MAKEPAD_BUILD=" " RUSTFLAGS="-Z allow-features=" RUSTC_BOOTSTRAP=1 \
      UNITS_REPRO="bash tools/run/fixture/ci_xcheck.sh wasm32-unknown-unknown lib" cargo_units "$log/wasm" WASMCHECK wasm32-check --lib --target wasm32-unknown-unknown
  done
}
# the GPU guards (affected.py `guard` lines: package, dir, target `lib` or `test:<name>`, filter): render tests of
# user-visible effects that broke more than once with every test green, on this node's real GPU under the JIT,
# after every landing that reaches their package or the JIT. A filter that matches no test fails: a renamed guard
# is no pass; so does a target that is neither. One unit `guard <pkg>` each: the bucket
# names the landing that changed its inputs, not every landing of the run. One at a time, on the lease's cores
# (its pools and JIT workers too: MAKEPAD_CPU_CORES).
# A guard's unit is `guard <pkg>` for its library's tests and `guard <pkg> --test <target>` for one test
# target's (affected.py guard_unit), its log `guard-<pkg>` or `guard-<pkg>@<target>`: two guards of one package
# (the Sandbox's store start and its still shadow edges, 11-12) are two units, each with its own log and verdict.
# guard_try: one run of step_guards' guard (pkg dir target_args filter unit out) into $log/$out, its result and
# failures said; bad=1 when it is red
guard_try() {
  if [ -z "$target_args" ]; then
    echo "$unit: no target $target"; r=""; status=1
  else
    if declare -F watched >/dev/null; then
      (cd "$dir" && busy_unit=$unit watched "$log/$out" env ${RELAX_JOBS:+MAKEPAD_CPU_CORES=$RELAX_JOBS} $B test "$pkg" $TP $target_args -- "$filter"); status=$?
      if watch_hung "$log/$out" "$unit"; then bad=1; r=""; return; fi
    else
      (cd "$dir" && exec env ${RELAX_JOBS:+MAKEPAD_CPU_CORES=$RELAX_JOBS} $B test "$pkg" $TP $target_args -- "$filter") > "$log/$out" 2>&1
      status=$?
    fi
    r=$(grep -E '^test result:' "$log/$out" | tail -1)
  fi
  echo "$unit $filter: ${r:-no result}"
  bad=1
  case "$r" in
    "test result: ok. 0 passed"*) echo "$unit: no test matches $filter";;
    "test result: ok."*) [ "$status" = 0 ] && bad=0;;
    *) [ ! -f "$log/$out" ] || test_failures "$log/$out";;
  esac
}
step_guards() {
  local status r bad target_args unit out red
  while read -r _ pkg dir target filter; do
    case "$target" in
      lib) target_args="--lib"; unit="guard $pkg"; out="guard-$pkg";;
      test:?*) target_args="--test ${target#test:}"; unit="guard $pkg $target_args"; out="guard-$pkg@${target#test:}";;
      *) target_args=""; unit="guard $pkg $target"; out="guard-$pkg@$target";;
    esac
    red=""
    if declare -F watched >/dev/null; then gate_mark "GATESTART $unit $(date +%s)"; fi
    guard_try > "$log/$out.said"
    # (no target, or a filter that matches no test: the same at every run, never a flake)
    if [ "$bad" = 1 ] && ! grep -q '^== stopped by ' "$log/$out.hung" 2>/dev/null && [ -n "${rerun:-}" ] && [ -n "$target_args" ] && [ "${r#test result: ok. 0 passed}" = "$r" ]; then
      red=$log/$out.red; mv "$log/$out" "$red"
      echo "$unit: red: it runs once more on this box at this tip before anyone is named"
      sed 's/^/  its first run: /' "$log/$out.said"
      if [ -s "$log/$out.hung" ]; then
        # The first watch's capture keeps its filename. Give the retry a fresh watch.
        out=$out.retry; guard_try
        cp "$log/$out" "${red%.red}"; out=${out%.retry}
      else
        guard_try
      fi
      if [ -n "${DEVHUB_KEEP:-}" ] && [[ hot-$out != *[[:space:][:cntrl:]/\\]* ]] && mkdir -p -- "$DEVHUB_KEEP/$run_dir"; then
        cp -p -- "$red" "$DEVHUB_KEEP/$run_dir/hot-$out.red"; cp -p -- "$log/$out" "$DEVHUB_KEEP/$run_dir/hot-$out"
        kept_out "$unit" "hot-$out.red" "hot-$out"
      fi
    else
      cat "$log/$out.said"
    fi
    if declare -F watched >/dev/null; then gate_mark "GATEEND $unit"; fi
    if [ "$bad" = 0 ]; then
      [ -z "$red" ] || echo "GATEFLAKE $unit :: $(grep -E '^FAILED [^ ]+$' "$red" | sed 's/^FAILED //' | sort -u | tr '\n' ' ')"
      unit_line ok "$unit"
    else fail="$fail $out"; echo "GATEREPRO $unit :: makepad test $pkg $TP $target_args -- $filter"; unit_line fail "$unit"; fi
  done < "$log/guards"
}
# a cold present takes about PRESENT_CORES cores (its JIT compiling, its first pipelines): five side by side on
# a gate's 8 cores ran a pool box to load 31 and missed their first frames; so at most a present per
# PRESENT_CORES of the lease's cores runs at once, and they split the lease's cores (RELAX_JOBS)
step_qpresent() {
  local cores=${RELAX_JOBS:-8} at
  at=$(( cores / ${PRESENT_CORES:-6} )); [ "$at" -ge 1 ] || at=1
  PRESENT_JOBS=$(( cores / at ))
  at_once qpresent_one "$log/presents" "$at"
}
# A unit hangs when a process of it parks, or when its tests run and make no progress for 9 min (no test result,
# its processes doing nothing, or nothing but a spin in a driver), past twice its last measure for that measure
# (MEASURE_S): unit_watch.sh beside it keeps its state, stops its processes, and it fails HUNG
# while the other units go on. A build, or a unit at work, is never a hang, however long it takes; one whose tests
# give no new result for BUSY_TIMES its last measure (GATE_TIMES), at least BUSY_FLOOR_S (bucket.rs SLOW_TIMES and
# SLOW_FLOOR_S), is said with a sample of its state (GATEBUSY), never stopped.
# watched <out> <cmd...>: the command in a session of its own (a background job of this shell leads no group:
# setsid execs in place) with unit_watch.sh beside it; its exit code, and <out>.hung when it hung. The watch is
# this gate's own file, wherever the gate runs from (test_run.sh runs it in a stub repo: a path from the tree's
# root started no watch there, and its hung stub sat 37 min, 11-08). Whichever of the two ends first is seen at
# once: the watch ends by itself once it stopped a hung unit, or once the unit ended (<out>.ended: its status is
# then the one this shell kept of it; a status lost even there is no pass), and a watch gone otherwise would leave
# its unit unbounded, so that unit is stopped and fails HUNG, saying why (UNIT_WATCH: another watch, for that test).
watched() {
  local out=$1 pid watcher code ended
  shift
  setsid "$@" > "$out" 2>&1 < /dev/null 4>&- &
  pid=$!
  B=$B BUSY_S=${busy_s:-0} BUSY_UNIT=${busy_unit:-} MEASURE_S=${measure_s:-0} CEILING_MB=${ceiling_mb:-$CEILING_FLOOR_MB} bash "${UNIT_WATCH:-$here/unit_watch.sh}" "$pid" "$out" 2> "$out.watch" &
  watcher=$!
  wait -n -p ended "$pid" "$watcher"; code=$?
  if [ "$ended" = "$pid" ]; then
    kill "$watcher" 2>/dev/null; wait "$watcher" 2>/dev/null
    return "$code"
  fi
  if [ -s "$out.ended" ]; then
    wait "$pid"; code=$?
    [ "$code" != 127 ] || { echo "== $(< "$out.ended"), and its exit status is lost: counted as failed" >> "$out"; code=1; }
    return "$code"
  fi
  if [ ! -s "$out.hung" ]; then
    echo "== its unit watch ended (exit $code) while it ran, which leaves it unbounded: $(tail -c 300 "$out.watch" | tr '\n' ' '); their state" > "$out.hung"
    kill -KILL -- "-$pid" 2>/dev/null
  fi
  wait "$pid"
}
# The parent may be collecting a parallel unit's stdout for later display.
gate_mark() {
  if { : >&4; } 2>/dev/null; then echo "$*" >&4; else echo "$*"; fi
}
# Record the watch's cause and evidence before the caller emits its unit or step verdict.
watch_hung() {
  local out=$1 unit=$2 hdr stop_tag="" word=HUNG
  [ -s "$out.hung" ] || return 1
  IFS= read -r hdr < "$out.hung"
  hdr=${hdr#== }; hdr=${hdr%; their state}
  if [[ $hdr == "stopped by "* ]]; then stop_tag=${hdr%%; Relax says: *}; stop_tag=${stop_tag%%; the busiest thread: *}; fi
  if [[ $hdr == "memory: "* ]]; then word=MEMORY stop_tag=${hdr#memory: }; fi
  echo "$word: ${stop_tag:+$stop_tag; }$unit; its stacks: ${out##*/}.hung in the run's kept logs"
  stage_manifest --kind unit --unit "${3:-$unit}" "${out##*/}" "${out##*/}.hung"
  echo "GATEOUT ${3:-$unit} :: ${out##*/} ${out##*/}.hung"
}
watched_step() {
  local step=$1 out=$2 rc
  shift 2
  gate_mark "GATESTEPSTART $step $(date +%s)"
  busy_unit="step $step" busy_s=0 measure_s=0 watched "$out" "$@"; rc=$?
  gate_mark "GATESTEPEND $step"
  if watch_hung "$out" "step $step" "$step"; then step_fail "$step"; return 1; fi
  return "$rc"
}
# hung_tests <run log> <--list log>: the tests the unit's last target started and did not finish: that target's
# tests (its --list section: the run's targets in the same order) less those it reported. A child's own run of a
# test inside its target's (the harness's self-exec: its `running 1 test` to `test result:`) is no target of its
# own (unit_watch_body.sh out_state)
hung_tests() {
  awk -v run="$1" 'BEGIN { while ((getline l < run) > 0) {
        if (l ~ /^running [0-9]+ tests?$/) { if (!d++) { k++; delete done; open = 1 } }
        else if (l ~ /^test result:/) { if (d && !--d) open = 0 }
        else if (match(l, /^test .* \.\.\. /)) done[substr(l, 6, RLENGTH - 10)] = 1 } }
    open && /^[0-9]+ tests, [0-9]+ benchmarks$/ { s++; next }
    open && s == k - 1 && /: test$/ { name = substr($0, 1, length($0) - 6); if (!(name in done)) print name }' "$2"
}
# test_failures <log>: a test run's failures as the bucket log keeps them: every failing test named in full, each
# with its first panics whole (where, and the message's first line; a first line that ends in a colon announces what
# follows, which the message is, so its last 12 lines come under it: a fixture harness's "run.sh failed:" said
# nothing of its failing case, 11-21), then the rest that says why (errors, the
# runner's own lines, its failed results), that middle cut to 12 lines of 400 characters (`head -20 | cut -c1-400`
# dropped the third failing test's name and every long assertion, 11-07). A panic is a test's when its thread
# is named for the test, else (a JIT report, a thread of its own) when it came after the run's last test status
# line before the test's FAILED; one test's panics once per place, a resumed unwind's `Box<dyn Any>` only alone.
# A compiler error's first 8 whole, where and what, ahead of that rest: relax says `<file>:<line>:<col>: E0433:
# <message>`, rustc `error[E0433]: <message>` with `--> <file>:<line>:<col>` below it, its file this checkout's
# (a path dependency that does not compile stops every test, and the log kept only `could not compile ... due to 2
# previous errors`: a red guard nobody could read without a rerun, 11-13)
test_failures() {
  awk -v root="$(pwd -P)/" -v lroot="$PWD/" '
  # a path, its part under this checkout
  function rel(s) {
    if (index(s, root) == 1) return substr(s, length(root) + 1)
    if (index(s, lroot) == 1) return substr(s, length(lroot) + 1)
    return s
  }
  # a JSON string field of a report line, its first line, unescaped
  function jstr(s, key,    i, v) {
    i = index(s, "\"" key "\":\""); if (!i) return ""
    s = substr(s, i + length(key) + 4)
    if (!match(s, /^([^"\\]|\\.)*/)) return ""
    v = substr(s, 1, RLENGTH); gsub(/\\\\/, "\001", v)
    i = index(v, "\\n"); if (i) v = substr(v, 1, i - 1)
    gsub(/\\"/, "\"", v); gsub(/\\t/, "\t", v)
    # (an awk gsub writes a backslash its own way: one awk doubled it)
    while ((i = index(v, "\001")) > 0) v = substr(v, 1, i - 1) "\\" substr(v, i + 1)
    return v
  }
  function add(name, loc, msg,    k) {
    k = name SUBSEP loc; if (k in seen) return 0; seen[k] = 1
    if (msg == "Box<dyn Any>") { if (!(name in boxed)) boxed[name] = loc " -- " msg; return 0 }
    np[name]++; pan[name, np[name]] = loc " -- " msg; return 1
  }
  function failed(name) { if (!(name in isfail)) { isfail[name] = 1; nf++; order[nf] = name } }
  function loose(loc, msg) { ns++; sl[ns] = loc; sm[ns] = msg; last_loc = loc; last_msg = msg; have_last = 1 }
  { sub(/\r$/, "") }
  { arrow = pend; pend = 0 }
  # the lines a panic message announced (its first line ends in a colon), up to what the runner says next
  cont && (/^note: / || /^  report: \{"kind":"panic"/ || /^test .* \.\.\. / || /^thread '\''/ || /^failures:$/ || /^---- / || /^stack backtrace:/ || /^GATE/) { cont = 0 }
  cont { if ($0 != "") { n = ++nt[cn, cj]; tl[cn, cj, n] = substr(rel($0), 1, 400) }; next }
  /^[^ ]+:[0-9]+:[0-9]+: (E[0-9]+|error)/ { nd++; if (nd <= 8) dg[nd] = substr(rel($0), 1, 400); next }
  /^error\[E[0-9]+\]/ { nd++; if (nd <= 8) { dg[nd] = substr($0, 1, 400); pend = nd }; next }
  arrow && /^ *--> / { l = $0; sub(/^ *--> /, "", l); dg[arrow] = substr(rel(l) ": " dg[arrow], 1, 400); next }
  # (a message whose first line ends in a colon says its case after it: a harness says "run.sh failed:" and then the
  # output of its child; any other keeps its first line alone, its later lines most often the dump of a value)
  want { want = 0; if (wname != "") { if (add(wname, wloc, $0) && $0 ~ /:$/) { cont = 1; cn = wname; cj = np[wname] } } else loose(wloc, $0); next }
  /^thread '\''.*'\''( \([0-9]+\))? panicked at .*:$/ {
    t = $0; sub(/^thread '\''/, "", t); sub(/'\''( \([0-9]+\))? panicked at .*$/, "", t)
    wloc = $0; sub(/^.* panicked at /, "", wloc); sub(/:$/, "", wloc)
    wname = (t == "main" || t == "<unnamed>") ? "" : t; want = 1; next
  }
  /^  report: \{"kind":"panic"/ { loose(jstr($0, "location"), jstr($0, "message")); next }
  # (the lines of a part end in their time, its --report-time: ... FAILED <1.234s>)
  /^test .* \.\.\. FAILED( <[0-9.]+s>)?$/ {
    name = $0; sub(/ <[0-9.]+s>$/, "", name); name = substr(name, 6, length(name) - 16); failed(name)
    for (i = 1; i <= ns; i++) add(name, sl[i], sm[i])
    if (!ns && !np[name] && !(name in boxed) && have_last) add(name, last_loc, last_msg)
    ns = 0; next
  }
  /^test .* \.\.\. (ok|ignored)/ { ns = 0; next }
  /^failures:$/ { list = 1; next }
  /^---- .* stdout ----$/ { list = 0; next }
  list && /^    [^ ]+$/ { failed(substr($0, 5)); next }
  /^test result:/ { list = 0 }
  /^error|^relax test: |^relax: |^verdict: jit-error |^test result: FAILED/ { nr++; if (nr <= 12) rest[nr] = substr($0, 1, 400) }
  END {
    for (i = 1; i <= nf; i++) {
      name = order[i]; print "FAILED " name
      for (j = 1; j <= np[name] && j <= 3; j++) {
        print "  panicked at " pan[name, j]
        n = nt[name, j]; from = n > 12 ? n - 11 : 1
        if (from > 1) print "    (" from - 1 " lines before these in the log)"
        for (k = from; k <= n; k++) print "    " tl[name, j, k]
      }
      if (np[name] > 3) print "  (and " np[name] - 3 " more of its panics in the log)"
      if (!np[name] && (name in boxed)) print "  panicked at " boxed[name]
    }
    if (!nf) for (i = 1; i <= ns && i <= 3; i++) print "panicked at " sl[i] " -- " sm[i]
    for (i = 1; i <= nd && i <= 8; i++) print dg[i]
    if (nd > 8) print "(and " nd - 8 " more compiler errors in the log)"
    for (i = 1; i <= nr && i <= 12; i++) print rest[i]
    if (nr > 12) print "(and " nr - 12 " more such lines in the log)"
  }' "$1"
}
# keep_artifacts <pkg> <name>: a failed unit's test artifacts (its package's part of $MAKEPAD_TEST_ARTIFACTS, the
# captures and logs makepad_test writes per test) into the lease's keep dir as artifacts-<name>/, which its holder
# copies back with the failed steps' logs: a red is inspected after the gate's lease and its scratch are gone. Its
# app homes stay behind (keep_logs.sh: never an app home's data). A passing unit's are not kept.
keep_artifacts() {
  local from=${MAKEPAD_TEST_ARTIFACTS:-}/$1 dest=artifacts-$2 keep_root to n
  [ -n "${DEVHUB_KEEP:-}" ] && [ -n "${MAKEPAD_TEST_ARTIFACTS:-}" ] && [ -d "$from" ] && [ ! -L "$from" ] || return 0
  case "$dest" in ""|"."|".."|-*|*/*|*\\*|*[[:space:][:cntrl:]]*) return 1;; esac
  case "$DEVHUB_KEEP" in /*) keep_root=$DEVHUB_KEEP;; *) keep_root=$PWD/$DEVHUB_KEEP;; esac
  to=$keep_root/$dest
  [ ! -L "$to" ] || return 1
  n=$(cd -- "$from" && find . -type f ! -path '*/home/*' -print0 |
    while IFS= read -r -d '' f; do mkdir -p -- "$to/${f%/*}" && cp -p -- "$f" "$to/$f" && echo copied; done | grep -c .)
  [ "$n" -gt 0 ] && echo "$3: its test artifacts kept as artifacts-$2 ($n files) in the lease's keep"
  return 0
}
# test_times <out> <unit>: a part's tests by their time (--report-time: `test <name> ... ok <1.234s>`) and the RSS its
# processes held while each ran, read against its watch's looks (<out>.rss: `<s in> <KB> <results so far>`,
# unit_watch_body.sh): a test ended at the first look that counts its result (a look late at most, HUNG_LOOK s) and
# began its time before that. Into <out>.tests, slowest first (`<s>\t<MB>\t<name>`, MB the most the part's processes
# held at a look while it ran: the tests beside it held their share), all of them as GATETESTS (`<name>=<s>/<MB>`
# by spaces: the next run deals the target's parts by them, GATE_TEST_TIMES) and the tests that ran at its highest look as GATEPEAKTESTS (`<MB> <s in> <name>..`), which the bucket's
# ledger keeps, each said for people too. A part of 151 Fab tests ran 17 min and held 14 GB, and its log named no
# test that took either (11-18).
test_times() {
  local out=$1 unit=$2 timed peak_mb peak_s at said
  awk -v rss="$out.rss" '
    BEGIN { while ((getline l < rss) > 0) { n++; split(l, f, " "); T[n] = f[1] + 0; R[n] = f[2] + 0; C[n] = f[3] + 0; if (!pk || R[n] > R[pk]) pk = n } }
    /^test .* \.\.\. / {
      k++
      if (!match($0, / <[0-9.]+s>$/)) next
      s = substr($0, RSTART + 2, RLENGTH - 4) + 0; l = substr($0, 1, RSTART - 1)
      if (!match(l, / \.\.\. (ok|FAILED)$/)) next
      name = substr(l, 6, RSTART - 6); sub(/ - should panic$/, "", name)
      for (e = 1; e < n && C[e] < k; e++) ;
      start = T[e] - s; kb = 0
      for (i = 1; i <= n; i++) if (T[i] >= start && T[i] <= T[e] && R[i] > kb) kb = R[i]
      if (!kb && n) kb = R[e]
      printf "%.1f\t%d\t%d\t%s\n", s, kb / 1024, (n && C[pk] < k && start <= T[pk]), name
    }' "$out" | LC_ALL=C sort -t "$(printf '\t')" -k1,1nr > "$out.tests.at"
  cut -f1,2,4 "$out.tests.at" > "$out.tests"
  timed=$(wc -l < "$out.tests"); timed=${timed// /}
  if [ "$timed" -gt 0 ]; then
    echo "GATETESTS $unit :: $(awk -F'\t' '{ printf "%s%s=%s/%s", (NR > 1 ? " " : ""), $3, $1, $2 }' "$out.tests")"
    echo "$unit: its slowest tests (of $timed timed; testrun-${out##*/testrun-}.tests in the run's kept logs): $(head -5 "$out.tests" | awk -F'\t' '{ printf "%s%s %s s%s", (NR > 1 ? ", " : ""), $3, $1, ($2 > 0 ? sprintf(" (the part held %.1f GB while it ran)", $2 / 1024) : "") }')"
  fi
  read -r peak_mb peak_s < <(awk '$2 + 0 > m { m = $2 + 0; t = $1 } END { if (m) print int(m / 1024), t }' "$out.rss" 2>/dev/null)
  if [ -n "${peak_mb:-}" ]; then
    at=$(awk -F'\t' '$3 == 1 { printf "%s%s", (n++ ? " " : ""), $4 }' "$out.tests.at")
    echo "GATEPEAKTESTS $unit :: $peak_mb $peak_s${at:+ $at}"
    said=$(awk -F'\t' '$3 == 1 { printf "%s%s (%s s)", (n++ ? ", " : ""), $4, $1 }' "$out.tests.at")
    [ -n "$said" ] && said="these ran: $said" || said="no timed test ran then"
    echo "$unit: at its highest look, $(awk -v m="$peak_mb" 'BEGIN { printf "%.1f", m / 1024 }') GB $peak_s s in, $said"
  fi
  rm -f "$out.tests.at"
}
# one package's test targets under the JIT, as `cargo test -p <pkg>` runs them (doc tests aside): its failing
# tests and panics, or HUNG and the tests it still ran, and the command that runs it alone (GATEREPRO)
testrun_one() {
  # (a split package's target: `test <pkg> <dir> --lib`, its unit `test <pkg> --lib`, its log its own)
  # (a long target's part: `test <pkg> <dir> --bin B part <i>/<k>`, shard_units: its share of the target's tests)
  local unit code r hung run repro name=$2${4:+-${*:4}} busy_unit busy_s measure_s m pk was ran= part= dealt names=() hdr stop_tag word=HUNG ceiling_mb=$CEILING_FLOOR_MB
  unit=$(unit_of "$@"); name=${name// /-}; name=${name//\//of}
  if [ "$#" -ge 6 ] && [ "${*: -2:1}" = part ]; then part=${*: -1}; set -- "${@:1:$#-2}"; fi
  # a stall said once its tests give no new result far past its last measure (watched)
  # (the unit's run only: its --list is no stall, nor stopped by the stop that stopped its run)
  m=${TIME_S[$unit]:-0}; busy_unit="" busy_s=0 measure_s=0
  [ "$ceiling_mb" = 0 ] || [ "$((${PEAK_MB[$unit]:-0} * CEILING_TIMES))" -le "$ceiling_mb" ] || ceiling_mb=$((${PEAK_MB[$unit]} * CEILING_TIMES))
  if [ -n "${NATIVE[$unit]+set}" ]; then
    # a target its Cargo.toml runs under cargo (shard_units), as `devhub test` runs it
    echo "$unit: under cargo, as its Cargo.toml's native-tests says: ${NATIVE[$unit]}"
    run=(env ${TEST_JOBS:+CARGO_BUILD_JOBS=$TEST_JOBS MAKEPAD_CPU_CORES=$TEST_JOBS RUST_TEST_THREADS=$TEST_JOBS} MAKEPAD_HIDE_WINDOWS=1 MAKEPAD_MUTE=1 cargo test --release -p "$2" "${@:4}")
    repro="cargo test --release -p $2${4:+ ${*:4}}"
  else
    run=(env ${TEST_JOBS:+RELAX_JOBS=$TEST_JOBS MAKEPAD_CPU_CORES=$TEST_JOBS RUST_TEST_THREADS=$TEST_JOBS} MAKEPAD_HIDE_WINDOWS=1 MAKEPAD_MUTE=1 $B test "$2" $TP "${@:4}")
    repro="makepad test $2 $TP${4:+ ${*:4}}"
  fi
  # (a part's seconds include its --list: what it costs its shard)
  local t0=$SECONDS
  if [ -n "$part" ]; then
    # its share of the target's tests (--list, deal_part by their last measures), run --exact; the same names
    # in every shard (one tree, one GATE_TEST_TIMES). A target that lists none (a harness of its own) runs whole
    # in part 1
    watched "$log/testrun-$name.list" "${run[@]}" -- --list; code=$?
    if [ "$code" != 0 ]; then
      echo "$unit: FAILED (its --list ended with exit $code)"
      tail -20 "$log/testrun-$name.list" | cut -c1-400
      echo "GATEREPRO $unit :: $repro -- --list"
      stage_manifest --kind unit --unit "$unit" "testrun-$name.list"
      echo "GATEOUT $unit :: testrun-$name.list"
      unit_line fail "$unit"; fail="$fail test:$name"; return
    fi
    dealt=$(deal_part "${unit% part *}" "$part" "$log/testrun-$name.list" "$log/testrun-$name.names")
    mapfile -t names < "$log/testrun-$name.names"
    if [ "${#names[@]}" -gt 0 ]; then
      echo "$unit: ${#names[@]} of its target's tests${dealt:+, $dealt} (testrun-$name.names in the run's kept logs)"
      # each test's time after its result (libtest's --report-time, which stable's libtest and the JIT's harness
      # take with RUSTC_BOOTSTRAP), which test_times reads: only a target that lists its tests gets it, a harness
      # of its own may refuse the flags
      run=("${run[0]}" RUSTC_BOOTSTRAP=1 "${run[@]:1}" -- "${names[@]}" --exact -Z unstable-options --report-time)
    elif grep -q ': test$' "$log/testrun-$name.list" || [ "${part%/*}" != 1 ]; then
      echo "$unit: no test of its target in its share"; echo "GATETIME $unit $((SECONDS - t0))"; unit_line ok "$unit"; return
    else
      echo "$unit: its target lists no tests (a harness of its own): this part runs it whole"
    fi
  fi
  busy_unit=$unit busy_s=$(( m * BUSY_TIMES > BUSY_FLOOR_S ? m * BUSY_TIMES : BUSY_FLOOR_S )) measure_s=$m
  watched "$log/testrun-$name" "${run[@]}"; code=$?
  busy_unit="" busy_s=0 measure_s=0
  # its seconds, which the next run deals the slowest units out by (GATE_TIMES); a hung unit's are no measure:
  # one stopped after 78 min took a shard of its own in the next run's deal, and every unit not measured yet with
  # it (as the slowest measured), 11-07. Nor are those of a run that ended before its tests started (its build
  # failed), nor its peak: a failed build's time stood for a 20-38 min unit's, and the next run's watch read it
  # against that, 11-16
  grep -qE '^running [0-9]+ tests?$' "$log/testrun-$name" && ran=1
  [ -z "$ran" ] || { [ "$code" != 0 ] && [ -s "$log/testrun-$name.hung" ]; } || echo "GATETIME $unit $((SECONDS - t0))"
  # the threads it ran on, which its seconds and peak were measured at (GATE_JOBS: unit_slots reads them by these)
  [ -z "$ran" ] || [ -z "${TEST_JOBS:-}" ] || echo "GATEJOBS $unit $TEST_JOBS"
  if [ -n "$ran" ] && [ -f "$log/testrun-$name.apps" ]; then
    echo "GATEAPPS $unit $(< "$log/testrun-$name.apps")"
  fi
  # its peak RSS, which the next run's shards start it by (GATE_PEAKS); a runaway's is no measure, and would lift its
  # own ceiling
  if [ -n "$ran" ] && ! grep -q '^== memory: ' "$log/testrun-$name.hung" 2>/dev/null && [ -s "$log/testrun-$name.peak" ]; then
    pk=$(< "$log/testrun-$name.peak"); was=${PEAK_MB[$unit]:-0}
    echo "GATEPEAK $unit $pk"
    # what held it then, largest first: a build the unit set off shows by name
    [ ! -s "$log/testrun-$name.peak.by" ] || echo "GATEPEAKBY $unit :: $(< "$log/testrun-$name.peak.by")"
    # far past the last peak its shard fitted it by beside the others (ram_room): said, so a red beside it reads
    # against the RAM it took (what ends a run is its ceiling, far past any measure: CEILING_FLOOR_MB)
    if [ "$was" -gt 0 ] && [ "$pk" -ge $((was * 3 / 2)) ] && [ "$pk" -ge $((was + 1024)) ]; then
      awk -v u="$unit" -v a="$pk" -v b="$was" 'BEGIN { printf "%s: peaked %.1f GB, %.1fx the %.1f GB of its last run\n", u, a / 1024, a / b, b / 1024 }'
    fi
  fi
  # its tests' times and the RSS each ran at: the slowest, and those that ran at its highest look
  [ -z "$ran" ] || [ "${#names[@]}" -eq 0 ] || test_times "$log/testrun-$name" "$unit"
  # (its targets' own results: a child's run of a test inside its target's is counted there)
  r=$(awk '/^running [0-9]+ tests?$/ { d++ } /^test result:/ && d && !--d { for (i = 1; i <= NF; i++) if ($i ~ /^(passed|failed);?$/) s[$i] += $(i - 1) } END { printf "%d passed, %d failed", s["passed;"], s["failed;"] }' "$log/testrun-$name")
  # (a unit that ended by itself as its watch said HUNG: it ended)
  if [ "$code" != 0 ] && [ -s "$log/testrun-$name.hung" ]; then
    # inside a target: its tests, listed (watched too), less those it reported
    if awk '/^running [0-9]+ tests?$/ { d++ } /^test result:/ { if (d) d-- } END { exit !d }' "$log/testrun-$name"; then
      if [ "${#names[@]}" -gt 0 ]; then
        # (a part: its own tests that did not finish, not the other parts')
        hung=$(hung_tests "$log/testrun-$name" "$log/testrun-$name.list" | grep -Fxf "$log/testrun-$name.names" | paste -sd' ' -)
      else
        watched "$log/testrun-$name.list" "${run[@]}" -- --list
        hung=$(hung_tests "$log/testrun-$name" "$log/testrun-$name.list" | paste -sd' ' -)
      fi
    fi
    # (stopped by hand: who stopped it and why first, which the master reads as a stop, not a hang)
    hdr=$(head -1 "$log/testrun-$name.hung" | sed 's/^== //; s/; their state$//'); stop_tag=""
    if [[ $hdr == "stopped by "* ]]; then stop_tag=${hdr%%; Relax says: *}; stop_tag=${stop_tag%%; the busiest thread: *}; fi
    if [[ $hdr == "memory: "* ]]; then word=MEMORY hdr=${hdr#memory: }; stop_tag=$hdr; fi
    echo "$unit: $word ($hdr: stopped; $r before it)"
    [ "$word" = HUNG ] || sed -n '/^-- /p; /^  /p' "$log/testrun-$name.hung" | sed '/^-- its stacks/,$d' | head -40 | cut -c1-240
    echo "$word: ${stop_tag:+$stop_tag; }${hung:-no test of a target: between its targets or before them}; its stacks: testrun-$name.hung in the run's kept logs"
    grep -E '"verdict"' "$log/testrun-$name.hung" | head -4 | cut -c1-400
    echo "GATEREPRO $unit :: $repro${hung:+ -- $hung --exact}"
    local t
    for t in ${hung:--}; do
      stage_manifest --kind hung --unit "$unit" --test "$t" --unit-log "testrun-$name" ${part:+--names "testrun-$name.names"} "testrun-$name.hung"
    done
    stage_manifest --kind unit --unit "$unit" "testrun-$name" "testrun-$name.hung" ${part:+"testrun-$name.names"}
    echo "GATEOUT $unit :: testrun-$name testrun-$name.hung${part:+ testrun-$name.names}"
    keep_artifacts "$2" "$name" "$unit"
    unit_line fail "$unit"; fail="$fail test:$name"; return
  fi
  if [ "$code" = 0 ]; then echo "$unit: ok ($r, $(grep -c '^test result:' "$log/testrun-$name") targets)"; unit_line ok "$unit"; return; fi
  echo "$unit: FAILED (exit $code; $r)"
  test_failures "$log/testrun-$name" | tee "$log/testrun-$name.said"
  if [ -z "${NATIVE[$unit]+set}" ] && grep -q '^FAILED ' "$log/testrun-$name.said"; then
    sed -n 's/^FAILED //p' "$log/testrun-$name.said" > "$log/testrun-$name.failed"
    printf '%s\t%s\t%s\t%s\t%s\n' "$unit" "$2" "${*:4}" "$(cat "$log/testrun-$name.apps" 2>/dev/null || echo 0)" "$log/testrun-$name.failed" >> "$log/compare"
  fi
  echo "GATEREPRO $unit :: $repro"
  stage_manifest --kind unit --unit "$unit" "testrun-$name" ${part:+"testrun-$name.names"}
  echo "GATEOUT $unit :: testrun-$name${part:+ testrun-$name.names}"
  keep_artifacts "$2" "$name" "$unit"
  unit_line fail "$unit"; fail="$fail test:$name"
}
# deal_part <target unit> <i>/<k> <list> <names file>: part i of k's share of a target's tests (<list>: its --list,
# `<name>: test`) into <names file>, sorted. Each test is dealt, the slowest first, to the part whose dealt tests' seconds are fewest
# (fewest tests, then the lowest part, on a tie), by its last measure (GATE_TEST_TIMES: `<target> :: <name>=<s> ..`
# by `;`, the bucket's newest of each test's GATETESTS); one not measured yet as the median measured, each 1 s when
# none is: then it is every k-th by sorted name. Every shard deals the same parts from the same list and times. Says
# the part's seconds when any test was measured. Dealt by sorted name, part 1 of the Fab bin's five held its slowest
# tests and ran 17 min beside parts of 3-4 (11-18).
deal_part() {
  python3 -I - "$1" "$2" "$3" "$4" "$queue/GATE_TEST_TIMES" <<'PY'
import os, statistics, sys
target, part, listed, out, times = sys.argv[1:6]
times = open(times).read() if os.path.exists(times) else ""
i, k = (int(n) for n in part.split("/"))
names = sorted({l[:-len(": test")] for l in open(listed).read().splitlines() if l.endswith(": test")})
secs = {}
for group in times.split(";"):
    unit, sep, tests = group.partition(" :: ")
    if sep and unit == target:
        for t in tests.split():
            name, _, s = t.rpartition("=")
            try:
                secs[name] = float(s)
            except ValueError:
                pass
known = [secs[n] for n in names if n in secs]
unknown = statistics.median(known) if known else 1.0
took = {n: secs.get(n, unknown) for n in names}
load, count, mine = [0.0] * k, [0] * k, []
for n in sorted(names, key=lambda n: (-took[n], n)):
    p = min(range(k), key=lambda p: (load[p], count[p], p))
    load[p] += took[n]
    count[p] += 1
    if p == i - 1:
        mine.append(n)
open(out, "w").write("".join(n + "\n" for n in sorted(mine)))
if known:
    print(f"{load[i - 1]:.0f} s of their last measures (the parts {min(load):.0f}-{max(load):.0f} s; {len(known)} of the target's {len(names)} measured)")
PY
}
# shard_units <runs file>: the run's units, slowest first (GATE_TIMES: `<unit>=<s>` by `;`, each one's last
# measured seconds; one not measured yet as the median measured, at least 60 s: as the slowest, one hung unit's
# 4694 s made each new unit a shard's worth, 11-07). Every shard of a run makes the same list (the same tree,
# GATE_PROVEN, GATE_RETRY and GATE_TIMES): the queue they share (next_told). A package measured over GATE_SPLIT_S
# (its targets' sum once split) runs as one unit per test target (`test <pkg> --lib`, `--bin <name>`,
# `--test <name>`): makepad-fab's 25 targets in series took 1650 s, one unit longer than a shard's share (11-07).
# So does a package whose Cargo.toml runs a target under cargo (`[package.metadata.makepad.native-tests]`, target =
# why): that target's unit runs `cargo test`, as `devhub test` routes it, and is said in <runs file>.native (unit,
# a tab, why); makepad-run's confined_macros re-runs its own binary as each case's runner, and under `makepad test`
# each runner was a JIT of its own: six at once took 41 GB, red in every tests bucket from the day it came (11-13).
shard_units() {
  python3 -I - "$1" "$queue/GATE_TIMES" "$queue/GATE_PROVEN" "${GATE_SPLIT_S:-600}" "${GATE_ONLY:-}" <<'PY'
import json, os, statistics, subprocess, sys
path, times, proven, split, only = sys.argv[1:6]
times, proven = (open(f).read() if os.path.exists(f) else "" for f in (times, proven))
only = {u for u in only.split(";") if u}
secs = {}
for t in times.split(";"):
    unit, _, s = t.rpartition("=")
    if unit:
        secs[unit] = float(s)
unknown = max(60.0, statistics.median(secs.values())) if secs else 60.0
proven = set(proven.split(";"))
def unit(w):
    return " ".join([w[0], w[1], *w[3:]])
def measure(pkg):
    parts = [s for u, s in secs.items() if u.startswith(f"test {pkg} ")]
    return sum(parts) if parts else secs.get(f"test {pkg}", 0.0)
metas = {}
def default_features(p):
    """The features `makepad test <pkg>` builds with (resolve.rs enabled_features of `default`)."""
    feats = p.get("features", {})
    hidden = {v[4:] for vs in feats.values() for v in vs if v.startswith("dep:")}
    implicit = {d.get("rename") or d["name"] for d in p.get("dependencies", []) if d.get("optional")} - hidden
    on, work = set(), ["default"]
    while work:
        r = work.pop()
        if r.startswith("dep:"):
            continue
        if "/" in r:
            dep = r.split("/", 1)[0]
            if dep in implicit:
                work.append(dep)
            continue
        if r in on:
            continue
        if r in feats:
            on.add(r)
            work.extend(feats[r])
        elif r in implicit:
            on.add(r)
    return on
def package(pkg, d):
    found = [p for m in metas.values() for p in m if p["name"] == pkg]
    if not found:
        meta = json.loads(subprocess.run(["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1", "--manifest-path", f"{d}/Cargo.toml"], check=True, capture_output=True, text=True).stdout)
        metas[meta["workspace_root"]] = meta["packages"]
        found = [p for p in meta["packages"] if p["name"] == pkg]
    return found[0]
def native_tests(pkg, d):
    """The targets its Cargo.toml runs under cargo, never the JIT (`lib`, `bin:<name>`, `test:<name>`), each with why."""
    return ((package(pkg, d).get("metadata") or {}).get("makepad") or {}).get("native-tests") or {}
def key(sel):
    return "lib" if sel == ["--lib"] else f"{sel[0][2:]}:{sel[1]}"
def targets(pkg, d):
    """The package's test targets as `makepad test <pkg>` runs them (cargo test's: its lib, bins and tests, less
    those whose required features its default ones lack: named alone, such a target is an error)."""
    p = package(pkg, d)
    on = default_features(p)
    out = []
    for t in p["targets"]:
        if not t.get("test", True) or not set(t.get("required-features", [])) <= on:
            continue
        kinds = set(t["kind"])
        if kinds & {"lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"}:
            out.append(["--lib"])
        elif "bin" in kinds:
            out.append(["--bin", t["name"]])
        elif "test" in kinds:
            out.append(["--test", t["name"]])
    return sorted(out)
def target_measure(u):
    """A target's seconds: its parts' (`<unit> part <i>/<k>`, each measured on its own) summed over
    the largest whole set measured (one missing a part, a hung one, as its parts' mean k times), else
    its own last measure as one unit."""
    groups = {}
    for name, s in secs.items():
        if name.startswith(u + " part "):
            i, _, k = name[len(u) + 6:].partition("/")
            if i.isdigit() and k.isdigit() and 0 < int(i) <= int(k):
                groups.setdefault(int(k), []).append(s)
    sums = [sum(g) if len(g) >= k else sum(g) / len(g) * k for k, g in groups.items()]
    return max(sums) if sums else secs.get(u, 0.0)
def parts(u):
    """How many parts a target runs in: one per GATE_SPLIT_S of its measure, as a package splits into its
    targets. makepad-fab's bin took 2242 s on 5 threads, its RAM capping how far it widened, while the
    run's even wall was 934 s: its shard ran 31 min past the others (11-18). GATE_ONLY's part of it
    (`<unit> part <i>/<k>`) says k itself: a bisect's probe has no measures."""
    for o in only:
        i, _, k = o[len(u) + 6:].partition("/") if o.startswith(u + " part ") else ("", "", "")
        if i.isdigit() and k.isdigit() and 0 < int(i) <= int(k):
            return int(k)
    m = target_measure(u)
    return int(-(-m // float(split))) if m > float(split) else 1
lines, native = [], []
for l in open(path).read().splitlines():
    w = l.split()
    if not w:
        continue
    declared = native_tests(w[1], w[2])
    # (a package GATE_ONLY names a target of runs split however long it measured: a bisect's probe
    # has no GATE_TIMES, and its makepad-fab stayed one unit that GATE_ONLY then left out; the probe
    # ran nothing and read as green at its red tip, 11-20)
    named = any(o.startswith(f"test {w[1]} ") for o in only) if len(w) == 3 else False
    if (len(w) == 3 and (named or measure(w[1]) > float(split))) or declared:
        sels = targets(w[1], w[2])
        for t in sorted(set(declared) - {key(sel) for sel in sels}):
            print(f"testrun: {w[1]}'s native-tests names {t}, which is none of its test targets")
        for sel in sels:
            u = unit(w + sel)
            # a target past GATE_SPLIT_S runs as k parts of its tests, dealt by their last measures
            # (deal_part); one under cargo stays whole
            k = 1 if key(sel) in declared else parts(u)
            if k > 1:
                m = target_measure(u)
                print(f"testrun: {u}: {m:.0f} s of its last measure, in {k} parts of its tests")
            for part in ([[]] if k == 1 else [["part", f"{i}/{k}"] for i in range(1, k + 1)]):
                pu = unit(w + sel + part)
                if part and pu not in secs:
                    secs[pu] = target_measure(u) / k
                if pu in proven:
                    print(f"{pu}: proven")
                    print(f"GATEUNIT proven {pu}")
                else:
                    lines.append(" ".join(w + sel + part))
                    if key(sel) in declared:
                        native.append(f"{pu}\t{declared[key(sel)]}")
    else:
        lines.append(l)
open(f"{path}.native", "w").write("".join(n + "\n" for n in native))
if only:
    lines = [l for l in lines if unit(l.split()) in only]
def took(line):
    return secs.get(unit(line.split()), unknown)
lines.sort(key=lambda l: (-took(l), l))
open(path, "w").write("".join(l + "\n" for l in lines))
print(f"testrun: {len(lines)} units, {sum(took(l) for l in lines):.0f} s of their last measures, the slowest first")
PY
}
# next_told: at_once's next unit for a free slot, from the queue the run's shards share (GATE_QUEUE=1; every shard's
# $log/runs is the same, its digest said once: GATEQUEUE <lease> <units> <digest>). It asks the run's dealer (the
# master's tests run, bucket.rs Dealer: GATEWANT <lease> <n>, this lease's n-th ask) and waits for the answer in
# the lease's $DEVHUB_TOLD (`<n> <index> <digest>`: the queue's line <index>; `<n> -`: none left; `<n> - <digest>`:
# this shard's queue is not the run's, none of it for this shard). A shard on a slow or busy box asks less often: a
# deal fixed at the start left the run's wall to the shard beside lane work, 1.20x its share (11-07).
next_told() {
  local said
  # its box is wanted for timed work (a bench box lent between timed series: devhub makes the lease's $DEVHUB_YIELD
  # file): it takes no more units, its last ones run on, and its shard asks for a lease again for the rest (bucket.rs
  # GATEYIELD). Its units ran to the end of the run's queue: a timed series waited 33 min behind such a shard (11-17).
  if [ -n "${DEVHUB_YIELD:-}" ] && [ -e "$DEVHUB_YIELD" ]; then
    local units
    units=$(printf '; %s' "${running[@]}"); units=${units#; }
    echo "GATEYIELD ${DEVHUB_LEASE:-none}"
    echo "testrun: its box is wanted for timed work ($(head -c 400 "$DEVHUB_YIELD" | tr '\n' ' ')): this shard takes no more units; its last units run on: ${units:-none}"
    return 1
  fi
  wants=$((wants + 1)); echo "GATEWANT ${DEVHUB_LEASE:-none} $wants"
  until said=$(grep -m1 "^$wants " "$DEVHUB_TOLD" 2>/dev/null); do sleep 0.2; done
  set -- $said
  if [ "$2" = - ]; then
    # (said: a shard whose last line was its last want read as one waiting for its answer, while a unit it still
    # ran hung, 11-12)
    local units
    units=$(printf '; %s' "${running[@]}"); units=${units#; }
    if [ -n "${3:-}" ] && [ "$3" != "$queue_digest" ]; then
      echo "testrun: this shard's queue $queue_digest is not the run's $3 (made from other measures): it takes none of it; its last units run on: ${units:-none}"
    else
      echo "testrun: the run's queue is dealt out; this shard's last units run on: ${units:-none}"
    fi
    return 1
  fi
  if [ "$3" != "$queue_digest" ]; then
    # (the dealer tells a shard of another queue none of the run's, above. One told a unit all the same says no
    # verdict on the landings: once its units end, its run ends as a lost lease's does and runs once more, its
    # units dealt again. A full run's shards asked after a master restart made their queue from newer measures,
    # and three failed here in 0 s: the run read red with no test failing, 11-17)
    echo "testrun: the dealer's queue $3 is not this shard's $queue_digest: no verdict from this shard"
    queue_other=1; return 1
  fi
  read -r -a f <<< "$(sed -n "$(($2 + 1))p" "$log/runs")"
  got=$((got + 1))
  ram_room "$(unit_of "${f[@]}")"
}
# ram_room <unit>: waits (its units ending) until the units this shard runs and <unit> fit the RAM its lease got
# (DEVHUB_RAM_MB), each at its last peak (GATE_PEAKS; one not measured yet at an even share of it); alone it
# starts: its lease got at least the largest unit's last peak (bucket.rs ram_floor, --ram-floor-gb). Three units at
# once peaked at 27-36 GB, so a shard asked 42.7 GB, which only the largest empty box beside a resident lane had (11-07).
ram_room() {
  [ -n "${DEVHUB_RAM_MB:-}" ] || return 0
  local u sum
  while [ "${#running[@]}" -gt 0 ]; do
    sum=${PEAK_MB[$1]:-$((DEVHUB_RAM_MB / at))}
    for u in "${running[@]}"; do sum=$((sum + ${PEAK_MB[$u]:-$((DEVHUB_RAM_MB / at))})); done
    [ "$sum" -gt "$DEVHUB_RAM_MB" ] || return 0
    reap_one
  done
}
# the runs side by side on the lease's cores: at most one per TEST_CORES of them, each with that many JIT jobs,
# test threads and CPU budget (MAKEPAD_CPU_CORES, which its pools and JIT workers size from): each of a shard's
# units took the whole box for its pools and all the lease's cores for its tests (11-08)
step_testrun() {
  local cores=${RELAX_JOBS:-8} at
  at=$(( cores / ${TEST_CORES:-4} )); [ "$at" -ge 1 ] || at=1
  TEST_JOBS=$(( cores / at ))
  even_wall
  if [ "${GATE_QUEUE:-}" = 1 ]; then
    echo "testrun: units of the run's queue, at most $at at once"
    at_once testrun_one "$log/runs" "$at" next_told unit_slots
  else
    echo "testrun: $(grep -c . "$log/runs") units, at most $at at once"
    at_once testrun_one "$log/runs" "$at" next_line unit_slots; got=$(grep -c . "$log/runs")
  fi
}
# With GATE_COMPARE=1 (the tests and full buckets), once every unit said its verdict: the tests that failed under the JIT
# run natively, by name, for what passes there and fails here (native_compare.py: GATENATIVE, RELAX-BUG)
step_native_compare() {
  python3 -I "$here/native_compare.py" "$log/compare" "$queue/GATE_NATIVE" "${GATE_COMPARE_S:-900}"
}
# even_wall: EVEN_S, the run's wall were its units' work (each one's last measured seconds by the threads it ran on,
# GATE_TIMES by GATE_JOBS; one not measured yet at a minute on a slot's threads) spread over all its shards' cores
# (GATE_SHARDS: `<shards> <cores each>`). Without GATE_SHARDS the even wall gives no unit extra threads.
even_wall() {
  EVEN_S=""
  local n c ts=0 u l
  read -r n c <<< "${GATE_SHARDS:-}"
  [ -n "$n" ] && [ -n "$c" ] && [ "$((n * c))" -gt 0 ] || return 0
  while read -r -a l; do
    [ "${#l[@]}" -gt 0 ] || continue
    u=$(unit_of "${l[@]}")
    ts=$((ts + ${TIME_S[$u]:-60} * ${JOBS_N[$u]:-$TEST_JOBS}))
  done < "$log/runs"
  EVEN_S=$((ts / (n * c)))
  echo "testrun: the run's work is $ts thread-s over $n shards of $c cores: an even wall of $EVEN_S s, which a longer unit takes more of a shard's slots to end in"
}
# unit_slots <free slots>: how many slots the unit in `f` takes (w) and its threads (unit_jobs). One, on a slot's
# TEST_JOBS; a long one more of the free ones, the threads that end its work in the run's even wall (EVEN_S), so the
# run's wall is no longer its own: makepad-fab's bin ran 18-30 min on 4 threads while its shards' other units
# ended (11-18). Within the lease's RAM (DEVHUB_RAM_MB): its last peak by the threads it ran on, a thread's share,
# beside its running units' last peaks; past that its threads are cut, said, never below a slot's.
# An app unit reserves two slots when the shard has them, on the slot's threads unless its work earns more.
# Its last count decides, including zero; before its first count the package's makepad-test dependency decides.
unit_slots() {
  local unit free=$1 work want had per ran_mb room u long_slots app_reason=""
  unit=$(unit_of "${f[@]}")
  if [ "$at" -ge 2 ]; then
    if [ -n "${APPS_N[$unit]+set}" ]; then
      [ "${APPS_N[$unit]}" -gt 0 ] && app_reason="its last run: ${APPS_N[$unit]} at once"
    elif grep -qE -e '^[[:space:]]*makepad-test[[:space:]]*[.=]' \
                  -e '^[[:space:]]*\[(target\..+\.)?(dev-)?dependencies\.makepad-test\]' \
                  -e '^[^#]*\bpackage[[:space:]]*=[[:space:]]*"makepad-test"' "${f[2]}/Cargo.toml" 2>/dev/null; then
      app_reason="its package tests with makepad-test"
    fi
    if [ -n "$app_reason" ]; then
      w=2
      echo "testrun: $unit launches apps ($app_reason): it needs at least 2 of the shard's $at slots"
    fi
  fi
  [ -n "${EVEN_S:-}" ] && [ "$EVEN_S" -gt 0 ] && [ -n "${TIME_S[$unit]:-}" ] || return 0
  had=${JOBS_N[$unit]:-$TEST_JOBS}
  work=$((${TIME_S[$unit]} * had))
  want=$(((work + EVEN_S - 1) / EVEN_S))
  [ "$want" -gt "$TEST_JOBS" ] || return 0
  long_slots=$(((want + TEST_JOBS - 1) / TEST_JOBS)); [ "$long_slots" -le "$free" ] || long_slots=$free
  [ "$long_slots" -gt 1 ] || return 0
  unit_jobs=$((long_slots * TEST_JOBS))
  if [ -n "${DEVHUB_RAM_MB:-}" ] && [ -n "${PEAK_MB[$unit]:-}" ]; then
    per=$(((${PEAK_MB[$unit]} + had - 1) / had)); [ "$per" -gt 0 ] || per=1
    ran_mb=0
    for u in "${running[@]}"; do ran_mb=$((ran_mb + ${PEAK_MB[$u]:-$((DEVHUB_RAM_MB / at))})); done
    room=$(((DEVHUB_RAM_MB - ran_mb) / per))
    if [ "$room" -lt "$unit_jobs" ]; then
      [ "$room" -ge "$TEST_JOBS" ] || room=$TEST_JOBS
      echo "testrun: $unit: $unit_jobs threads end its work in the even wall, $room fit the lease's $((DEVHUB_RAM_MB / 1024)) GB at its last peak ($((${PEAK_MB[$unit]} / 1024)) GB on $had threads) beside its running units' ${ran_mb} MB: it runs on $room"
      unit_jobs=$room; long_slots=$(((room + TEST_JOBS - 1) / TEST_JOBS)); [ "$long_slots" -le "$free" ] || long_slots=$free
    fi
  fi
  [ "$unit_jobs" -gt "$TEST_JOBS" ] || { unit_jobs=""; return 0; }
  w=$long_slots
  echo "testrun: $unit takes $w of the shard's $at slots, $unit_jobs threads: its last run ${TIME_S[$unit]} s on $had threads, the run's even wall $EVEN_S s"
}
if [ "$mode" = testrun ]; then
  QBASE=${2:?testrun <base sha> <commercial base sha|->}; QCBASE=${3:--}
  GATE_TIMES_FILE="$queue/GATE_TIMES" python3 -I "$here/affected.py" --runs "$QBASE" "$QCBASE" > "$log/affected" 2> "$log/affected.err" || { cat "$log/affected.err"; echo "GATESTEP fail affected"; echo "NODEGATE-FAIL: affected"; exit 1; }
  [ ! -s "$log/affected.err" ] || cat "$log/affected.err" >&2
  : > "$log/runs"
  # (a line's words after its directory go to `makepad test`: a package's test variant, affected.py variants)
  while read -r -a f; do
    unit=$(unit_of test "${f[@]:1}")
    if proven "$unit"; then echo "$unit: proven"; unit_line proven "$unit"
    else echo "test ${f[*]:1}" >> "$log/runs"; fi
  done < <(grep '^tests ' "$log/affected")
  shard_units "$log/runs" || { echo "GATESTEP fail shard"; echo "NODEGATE-FAIL: shard"; exit 1; }
  declare -A PEAK_MB=() TIME_S=() JOBS_N=() APPS_N=() NATIVE=()
  while IFS=$'\t' read -r nu why; do [ -z "$nu" ] || NATIVE[$nu]=$why; done < "$log/runs.native"
  IFS=';' read -r -a peaks <<< "${GATE_PEAKS:-}"
  for pk in "${peaks[@]}"; do [ -z "$pk" ] || PEAK_MB[${pk%=*}]=${pk##*=}; done
  IFS=';' read -r -a times <<< "${GATE_TIMES:-}"
  for tm in "${times[@]}"; do [ -z "$tm" ] || TIME_S[${tm%=*}]=${tm##*=}; done
  IFS=';' read -r -a jobs <<< "${GATE_JOBS:-}"
  for jb in "${jobs[@]}"; do [ -z "$jb" ] || JOBS_N[${jb%=*}]=${jb##*=}; done
  IFS=';' read -r -a apps <<< "${GATE_APPS:-}"
  for ap in "${apps[@]}"; do [ -z "$ap" ] || APPS_N[${ap%=*}]=${ap##*=}; done
  got=0; wants=0
  if [ "${GATE_QUEUE:-}" = 1 ]; then
    [ -n "${DEVHUB_TOLD:-}" ] || { echo "GATESTEP fail queue"; echo "NODEGATE-FAIL: queue (no \$DEVHUB_TOLD: no devhub lease of a hub that tells one)"; exit 1; }
    queue_digest=$(git hash-object "$log/runs" | cut -c1-12)
    echo "GATEQUEUE ${DEVHUB_LEASE:-none} $(grep -c . "$log/runs") $queue_digest"
  fi
  queue_other=""
  if [ -s "$log/runs" ] && timed step_jit; then timed step_testrun; fi
  if [ "${GATE_COMPARE:-}" = 1 ] && [ -s "$log/compare" ]; then timed step_native_compare; fi
  who="[lease ${DEVHUB_LEASE:-none} lane ${MAKEPAD_TEST_LANE:-none} at $(git rev-parse --short=10 HEAD 2>/dev/null || echo unknown) in $PWD]"
  # (4: devhub's LOST_EXIT, a run with no verdict that its bucket runs once more)
  if [ -n "$queue_other" ]; then echo "testrun: no verdict: told a unit of another queue $who"; exit 4; fi
  if [ -n "$fail" ]; then echo "NODEGATE-FAIL:$fail $who"; exit 1; fi
  echo "NODEGATE-OK testrun $got packages $who"; exit 0
fi
if [ "$mode" = tests ]; then
  QBASE=${2:?tests <base sha> <commercial base sha|->}; QCBASE=${3:--}
  python3 -I "$here/affected.py" --tests "$QBASE" "$QCBASE" > "$log/affected" 2> "$log/affected.err" || { tail -5 "$log/affected.err"; echo "GATESTEP fail affected"; echo "NODEGATE-FAIL: affected"; exit 1; }
  filter_units tests "$log/tests"
  timed step_testcheck
  if [ -n "$fail" ]; then echo "NODEGATE-FAIL:$fail"; exit 1; fi
  echo "NODEGATE-OK tests $(grep -c . "$log/tests") test checks"; exit 0
fi
if [ "$mode" = deps ]; then
  QBASE=${2:?deps <base sha> <commercial base sha|->}; QCBASE=${3:--}
  python3 -I "$here/affected.py" "$QBASE" "$QCBASE" > "$log/affected" 2> "$log/affected.err" || { tail -5 "$log/affected.err"; echo "GATESTEP fail affected"; echo "NODEGATE-FAIL: affected"; exit 1; }
  filter_units cargo "$log/cargo"
  timed step_depcheck
  if [ -n "$fail" ]; then echo "NODEGATE-FAIL:$fail"; exit 1; fi
  echo "NODEGATE-OK deps $(grep -c . "$log/cargo") cargo checks"; exit 0
fi
if [ "$mode" = checks ]; then
  QBASE=${2:?checks <base sha> <commercial base sha|->}; QCBASE=${3:--}
  python3 -I "$here/affected.py" "$QBASE" "$QCBASE" > "$log/affected" 2> "$log/affected.err" || { tail -5 "$log/affected.err"; echo "GATESTEP fail affected"; echo "NODEGATE-FAIL: affected"; exit 1; }
  grep '^why' "$log/affected"
  filter_units check "$log/checks"
  filter_units boundary "$log/boundaries"
  if [ -x "${MAKEPAD_LOADER:-}" ]; then B=$MAKEPAD_LOADER
  else cargo build --profile host -q -p makepad-run --bin makepad || { echo "GATESTEP fail build"; echo "NODEGATE-FAIL: build"; exit 1; }; B=$T/host/makepad; fi
  timed step_qcheck
  if [ -n "$fail" ]; then echo "NODEGATE-FAIL:$fail"; exit 1; fi
  echo "NODEGATE-OK checks $(grep -c . "$log/checks") checks $(grep -c . "$log/boundaries") boundary audits"; exit 0
fi
# libs: `makepad check` of every library of the root workspace, both repos (affected.py --libs), side by side on
# the lease's cores as the fast bucket's checks run (step_qcheck), each its unit `check <pkg>`. `makepad check`
# borrow-checks only the package it names, and the gate packages stand in for the rest: a relax change that passed
# a 317-package corpus broke makepad-csg-sdf, outside it, and held Fab's and Sandbox's suites (11-17). A shard of its
# own beside the tests bucket's when its landings reach the JIT, and the full bucket's every run (bucket.rs).
if [ "$mode" = libs ]; then
  python3 -I "$here/affected.py" --libs > "$log/affected" 2> "$log/affected.err" || { tail -5 "$log/affected.err"; echo "GATESTEP fail affected"; echo "NODEGATE-FAIL: affected"; exit 1; }
  filter_units check "$log/checks"
  if timed step_jit; then timed step_qcheck; fi
  if [ -n "$fail" ]; then echo "NODEGATE-FAIL:$fail"; exit 1; fi
  echo "NODEGATE-OK libs $(grep -c . "$log/checks") checks"; exit 0
fi
if [ "$mode" = hot ]; then
  QBASE=${2:?hot <makepad base sha> <commercial base sha|->}; QCBASE=${3:--}
  export PRESENT_WARM=1 PRESENT_WAIT=480 SETTLE=3  # the wait: see fast below
  rerun=1  # a red present or guard runs once more before anyone is named (the head of this file)
  if HOT=1 timed step_affected; then
    grep '^present ' "$log/affected" > "$log/presents"
    grep '^guard ' "$log/affected" > "$log/guards"
    if timed step_jit; then
      timed step_qpresent
      [ ! -s "$log/guards" ] || timed step_guards
    fi
  fi
  who="[lease ${DEVHUB_LEASE:-none} lane ${MAKEPAD_TEST_LANE:-none} at $(git rev-parse --short=10 HEAD 2>/dev/null || echo unknown) in $PWD]"
  if [ -n "$fail" ]; then echo "NODEGATE-FAIL:$fail $who"; exit 1; fi
  echo "NODEGATE-OK hot$sum $who"; exit 0
fi
if [ "$mode" = fast ]; then
  QBASE=${2:?fast <makepad base sha> <commercial base sha|->}; QCBASE=${3:--}
  # warm presents take 3-20 s alone, but a JIT binary new to the box, built here or prebuilt, starts on an empty JIT
  # cache: its presents cold-precompile at O3 before frame 1 (Fab ~196k fns on 6 cores), while compile errors and panics
  # still fail immediately via settle_errors; hangs still fail after the wait
  export PRESENT_WARM=1 PRESENT_WAIT=${PRESENT_WAIT:-480}
  timed step_private
  start_statics
  if timed step_affected; then
    filter_units check "$log/checks"
    filter_units boundary "$log/boundaries"
    filter_units present "$log/presents"
    filter_units cargo "$log/cargo"
    filter_units tests "$log/tests"
    # the depcheck runs beside the presents (screen- and frame-bound: few cores busy), not beside the JIT build
    # or the checks, which it slowed by 11-27 s on a pool box; with no presents, beside the checks. Its output and
    # failures join after them.
    depcheck=""
    start_depcheck() { rm -f "$log/depcheck.fail"; ( fail=""; timed step_depcheck; timed step_testcheck; timed step_wasmcheck; printf '%s' "$fail" > "$log/depcheck.fail" ) 4>&1 > "$log/depcheck.out" 2>&1 & depcheck=$!; }
    # a JIT or kernel change runs the library suites under the JIT too (the full gate always does)
    suites=0; git diff --quiet "$QBASE" HEAD -- libs/relax 2>/dev/null || suites=1
    ! grep -q '^suite ' "$log/affected" || suites=1
    # the warm-strict gate: a JIT change, or a failure of it not passed since
    warm_strict=0; git diff --quiet "$QBASE" HEAD -- libs/relax 2>/dev/null || warm_strict=1
    case ";${GATE_RETRY:-};" in *";$WARM_STRICT_UNIT;"*) warm_strict=1;; esac
    need_jit=0
    [ ! -s "$log/checks" ] && [ ! -s "$log/boundaries" ] && [ ! -s "$log/presents" ] && [ -z "${GATE_RETRY:-}" ] || need_jit=1
    if grep -qx 'devhub yes' "$log/affected" && ! proven "devhub makepad-devhub"; then need_jit=1; fi
    if [ "$suites" = 1 ]; then
      for p in $JIT_SUITES; do proven "suite $p" || need_jit=1; done
    fi
    [ "$warm_strict" = 0 ] || proven "$WARM_STRICT_UNIT" || need_jit=1
    if [ "$need_jit" = 0 ]; then echo "jit: skipped (every unit proven)"; fi
    if [ "$need_jit" = 0 ] || timed step_jit; then
      timed step_devhub
      [ -s "$log/presents" ] || start_depcheck
      timed step_qcheck
      [ -n "$depcheck" ] || start_depcheck
      timed step_qpresent
      [ "$suites" = 0 ] || timed step_jit_suites
      [ "$warm_strict" = 0 ] || timed step_warm_strict
    fi
    # (a JIT that did not build: alone, its verdict all the same)
    [ -n "$depcheck" ] || start_depcheck
    # its verdict is the file it writes last: a depcheck that ended without one (killed, or not waited
    # for) fails the gate, never passes unseen
    wait "$depcheck"; code=$?; cat "$log/depcheck.out"
    if [ "$code" = 0 ] && [ -f "$log/depcheck.fail" ]; then fail="$fail$(cat "$log/depcheck.fail")"
    else echo "depcheck: ended without a verdict (exit $code)"; step_fail depcheck; fi
  fi
  join_statics
  who="[lease ${DEVHUB_LEASE:-none} lane ${MAKEPAD_TEST_LANE:-none} at $(git rev-parse --short=10 HEAD 2>/dev/null || echo unknown) in $PWD]"
  if [ -n "$fail" ]; then echo "NODEGATE-FAIL:$fail $who"; exit 1; fi
  echo "NODEGATE-OK fast$sum $who"; exit 0
fi
timed step_private
if timed step_build; then
  case $mode in
    full) for s in $STEPS_FULL; do timed $s; done;;
    full-a) for s in $STEPS_A; do timed $s; done;;
    full-b) for s in $STEPS_B; do timed $s; done;;
    full-t) for s in $STEPS_T; do timed $s; done;;
    stage) timed step_check_stage; timed step_present_stage;;
    *) step_fail bad-mode;;
  esac
fi
# whose verdict this is: the lease, lane and commit (a lane reading it from a shared file checks them)
who="[lease ${DEVHUB_LEASE:-none} lane ${MAKEPAD_TEST_LANE:-none} at $(git rev-parse --short=10 HEAD 2>/dev/null || echo unknown)]"
if [ -n "$fail" ]; then echo "NODEGATE-FAIL:$fail $who"; exit 1; fi
echo "NODEGATE-OK$sum $who"
