#!/bin/bash
# Regression test: the hot bucket's GPU guards (affected.py GUARDS, land_gate.sh step_guards) are units of their
# own, `guard <pkg>` (a library's) or `guard <pkg> --test <target>` (a test target's: the Sandbox has two, one
# unit and log per package could not tell them apart, 11-12), so the bucket names the landing that changed a red
# guard's inputs, not every landing of the
# run (MATRIXFX's first guard failed as a step, blamed on all of them, 11-06). A guard runs when the diff reaches
# its package or the JIT (it runs under the JIT), and while it is red (GATE_RETRY) whatever the diff reaches; not
# for a diff that reaches neither. A guard runs its own target: the library's tests or one test target (Fab's). A
# workspace of stub crates under the gate's package names in a temporary git repo, its JIT a stub whose `makepad
# test` fails the guard when the guarded crate says BROKEN; needs cargo, git and python3, nothing of this tree but
# the gate's scripts. A stub app also presents and only reports its check verdict when the gate ends it.
# A nested gate must not publish into the outer lease's keep.
unset DEVHUB_KEEP
here=$(cd "$(dirname "$0")" && pwd)
dir=$(mktemp -d "${TMPDIR:-/tmp}/guard_units.XXXXXX") || exit 2
trap 'rm -rf -- "$dir"' EXIT
export CARGO_TARGET_DIR=$dir/target
export JIT_SUITES=makepad-render
unset GATE_PROVEN GATE_RETRY
g() { git -C "$dir/repo" -c user.name=guard-units -c user.email= -c commit.gpgsign=false "$@" > /dev/null; }
put() { mkdir -p "$dir/repo/$(dirname "$1")"; printf '%s\n' "$2" > "$dir/repo/$1"; }
lib() { # lib <dir> <package> [lib.rs]: a stub library crate
  put "$1/Cargo.toml" "[package]
name = \"$2\"
version = \"0.1.0\"
edition = \"2021\""
  put "$1/src/lib.rs" "${3:-pub fn f() {}}"
}
pkgs="apps/stage:makepad-stage apps/scope:makepad-scope apps/sandbox:makepad-sandbox apps/fab:makepad-fab
  apps/synth:makepad-app-synth apps/calculator:makepad-app-calculator platform:makepad-platform draw:makepad-draw
  examples/counter:makepad-example-counter story/web_export:makepad-story-web-export widgets/core:makepad-widgets-core
  widgets:makepad-widgets tools/run_android:makepad-run-android libs/relax/codegen:guard-units-codegen
  libs/render:makepad-render"
members='"tools/run"'
for p in $pkgs; do lib "${p%%:*}" "${p#*:}"; members="$members, \"${p%%:*}\""; done
put Cargo.toml "[workspace]
members = [$members]
resolver = \"2\""
put tools/run/Cargo.toml '[package]
name = "makepad-run"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "makepad"
path = "src/main.rs"

[dependencies]
guard-units-codegen = { path = "../../libs/relax/codegen" }'
put tools/run/src/main.rs '// `makepad test <package> --lib -- <filter>` or `--test <name> -- <filter>` in the package dir: one guard
// test, failing when the source says BROKEN, not compiling (relax'"'"'s error lines, no test result) when it says
// DEPBROKEN; each run is said in GUARD_UNITS_LOG, as `<package>` for the library, `<package>@<name>` for a test
// target
use std::io::Write;
fn main() {
    let args: Vec<String> = std::env::args().collect();
    // the gate tests under the profile devhub test runs: release with the checks (land_gate.sh TP)
    assert_eq!(args.get(3..5), Some(&["--profile".to_string(), "release-checks".to_string()][..]), "not the checked release profile: {args:?}");
    let args: Vec<String> = args[..3].iter().chain(&args[5..]).cloned().collect();
    let pkg = args.get(2).cloned().unwrap_or_default();
    let target = match args.get(3).map(String::as_str) {
        Some("--lib") => String::new(),
        Some("--test") => format!("@{}", args.get(4).cloned().unwrap_or_default()),
        other => panic!("no target: {other:?}"),
    };
    let src = std::fs::read_to_string("src/lib.rs").unwrap_or_default();
    if let Ok(log) = std::env::var("GUARD_UNITS_LOG") {
        writeln!(std::fs::OpenOptions::new().create(true).append(true).open(log).unwrap(), "{pkg}{target}").unwrap();
    }
    if src.contains("DEPBROKEN") {
        let here = std::env::current_dir().unwrap();
        eprintln!("{}/src/lib.rs:2:5: E0433: failed to resolve: could not find orch in the crate root", here.display());
        eprintln!("error: could not compile guard-units-dep (lib) due to 1 previous error");
        std::process::exit(101);
    }
    if src.contains("BROKEN") {
        println!("test gpu_guard::zoom ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored");
        std::process::exit(101);
    }
    println!("test gpu_guard::zoom ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored");
}'
g init -q -b base && g add -A && g commit -q -m base
base=$(git -C "$dir/repo" rev-parse HEAD)
(cd "$dir/repo" && cargo build -q --release -p makepad-run --bin makepad) || { echo "guard_units FAILED: the stub JIT did not build"; exit 1; }
export MAKEPAD_LOADER=$CARGO_TARGET_DIR/release/makepad
branch() { # branch <name> <dir> <package> <lib.rs>: one change off the base
  g checkout -q -b "$1" "$base"; lib "$2" "$3" "$4"; g commit -q -am "$1"
}
branch scope apps/scope makepad-scope '// BROKEN
pub fn f() {}'
branch depbroken apps/scope makepad-scope '// DEPBROKEN
pub fn f() {}'
branch jit libs/relax/codegen guard-units-codegen 'pub fn f() { let _ = 1; }'
branch fab apps/fab makepad-fab '// BROKEN
pub fn f() {}'
branch sandbox apps/sandbox makepad-sandbox '// BROKEN
pub fn f() {}'
branch other apps/stage makepad-stage 'pub fn f() {}
pub fn g() {}'
fail=""
# guard <label> <rev> <ran: guard runs | -> <want: grep -x'd lines, | between> [<none: a line that must not be>]
guard() {
  local out ran want
  g checkout -q "$2"
  rm -f "$dir/ran"
  # only the guards: no app presents in this workspace
  out=$(cd "$dir/repo" && HOT=1 python3 -I "$here/affected.py" "$base" - 2>&1 | grep '^guard ' > "$dir/guards"
        cd "$dir/repo" && log=$dir B=$MAKEPAD_LOADER GUARD_UNITS_LOG=$dir/ran bash -c '. <(sed -n "/^TP=/p; /^unit_line()/p; /^test_failures()/,/^}/p; /^guard_try()/,/^}/p; /^step_guards()/,/^}/p" "$0"); fail=""; step_guards; echo "fail=$fail"' "$here/land_gate.sh" 2>&1)
  ran=$(sort "$dir/ran" 2>/dev/null | paste -sd' ' -)
  # a function of the gate this test does not source: its guards never ran, said as such (guard_try, split out
  # of step_guards by 9b0af63c33, was missing here and every case said only `ran: none`, 11-24)
  ! echo "$out" | grep -q 'command not found' || fail="$fail $1(a land_gate.sh function step_guards calls is not sourced here: $(echo "$out" | grep -m1 'command not found'))"
  [ "${ran:--}" = "$3" ] || fail="$fail $1(ran: ${ran:-none}; want $3)"
  local IFS='|'
  for want in $4; do
    echo "$out" | grep -qxF -- "$want" || { fail="$fail $1(no \`$want\`)"; echo "$out" | tail -12; }
  done
  [ -z "$5" ] || ! echo "$out" | grep -qF -- "$5" || fail="$fail $1(has \`$5\`)"
}
guard scope scope makepad-scope "GATEUNIT fail guard makepad-scope|GATEREPRO guard makepad-scope :: makepad test makepad-scope --profile release-checks --lib -- gpu_guard|fail= guard-makepad-scope"
# a guard whose dependency does not compile says the compiler's errors, file:line and message, not only that it
# could not compile (the hot bucket's makepad-scope red kept `due to 2 previous errors` alone, 11-13)
guard depbroken depbroken makepad-scope "apps/scope/src/lib.rs:2:5: E0433: failed to resolve: could not find orch in the crate root|GATEUNIT fail guard makepad-scope|fail= guard-makepad-scope"
guard fab fab makepad-fab@xr_far_face "GATEUNIT fail guard makepad-fab --test xr_far_face|GATEREPRO guard makepad-fab --test xr_far_face :: makepad test makepad-fab --profile release-checks --test xr_far_face -- a_far_wall_face_shows_no_darker_layers_in_the_headset|fail= guard-makepad-fab@xr_far_face"
# two guards of one package: a unit and a log each, not one `guard makepad-sandbox` the second overwrote
guard sandbox sandbox "makepad-sandbox@penumbra_still makepad-sandbox@store_play_ready" "GATEUNIT fail guard makepad-sandbox --test store_play_ready|GATEUNIT fail guard makepad-sandbox --test penumbra_still|fail= guard-makepad-sandbox@store_play_ready guard-makepad-sandbox@penumbra_still"
guard jit jit "makepad-fab@xr_far_face makepad-render makepad-sandbox@penumbra_still makepad-sandbox@store_play_ready makepad-scope" "GATEUNIT ok guard makepad-fab --test xr_far_face|GATEUNIT ok guard makepad-render|GATEUNIT ok guard makepad-sandbox --test penumbra_still|GATEUNIT ok guard makepad-sandbox --test store_play_ready|GATEUNIT ok guard makepad-scope|fail="
guard other other - "fail=" "GATEUNIT"
GATE_RETRY="guard makepad-scope" guard retry other makepad-scope "GATEUNIT ok guard makepad-scope|fail="
# a red guard reruns alone, not its package's other guards
GATE_RETRY="guard makepad-sandbox --test penumbra_still" guard retry-one other makepad-sandbox@penumbra_still "GATEUNIT ok guard makepad-sandbox --test penumbra_still|fail="
# A check that finishes during shutdown must count against the present unit. Install the
# handler before announcing the frame so even an immediate quit gets the verdict.
cat > "$dir/present.py" <<'PYAPP'
import signal
import sys

report = sys.argv[sys.argv.index("--report-to") + 1]
case = sys.argv[sys.argv.index("--report-to") + 2]

def quit_app(*_):
    if case == "late-verdict":
        with open(report, "a") as stream:
            stream.write("error\tlate type error\n")
        sys.exit(101)
    sys.exit(0)

signal.signal(signal.SIGTERM, quit_app)
with open(report, "w") as stream:
    stream.write("present\n")
while True:
    signal.pause()
PYAPP
for name in late-verdict clean-verdict; do
  out=$(log=$dir B="python3 $dir/present.py" DEVHUB_KEEP= SETTLE=0 bash -c '
    . <(sed -n "/^unit_of()/p; /^unit_line()/p; /^qpresent_one()/,/^}/p; /^present()/,/^}/p; /^present_keep()/,/^}/p; /^settle_errors()/p" "$0")
    fail="" rerun=""
    qpresent_one present "$1" .
    echo "fail=$fail"
  ' "$here/land_gate.sh" "$name" 2>&1)
  echo "$out"
  if [ "$name" = late-verdict ]; then
    echo "$out" | grep -qxF "fail= $name-check" && echo "$out" | grep -qxF "GATEUNIT fail present $name" &&
      echo "$out" | grep -q 'app check failed after the first frame.*late type error' || fail="$fail $name"
  else
    echo "$out" | grep -qxF "fail=" && echo "$out" | grep -qxF "GATEUNIT ok present $name" || fail="$fail $name"
  fi
  if echo "$out" | grep -q 'command not found'; then fail="$fail $name(missing gate function)"; fi
done
if [ -n "$fail" ]; then echo "guard_units FAILED:$fail"; exit 1; fi
echo "guard_units: ok"
