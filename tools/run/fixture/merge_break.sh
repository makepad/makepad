#!/bin/bash
# Regression test: two branches that merge cleanly, each one checking clean alone, whose merge breaks a caller's
# test fail the fast bucket's test-target check (land_gate.sh tests) on the merge, naming the caller's tests; each
# branch alone passes it. One landing changed a fn's arguments, another added a #[cfg(test)] caller of the old
# ones, and makepad-fab's tests broke while every bucket said ok (11-05). A test's own warning fails its target too
# (zero warnings: a WARN line, green, was fixed by no one, 11-16), the warning said. A user with no test target
# (no gate package, not changed) that the signature breaks fails the fast bucket's depcheck (land_gate.sh deps) on
# the landing that broke it, naming it; a user with tests is left to the test-target check: no test target, no
# check of it at all, until a later diff happened to reach it (11-08). A workspace of the crates, and stubs under the
# gate's package names that affected.py asks for, in a temporary git repo; needs cargo, git and python3, nothing of
# this tree but the gate's scripts.
# A nested gate must not publish into the outer lease's keep.
unset DEVHUB_KEEP
here=$(cd "$(dirname "$0")" && pwd)
dir=$(mktemp -d "${TMPDIR:-/tmp}/merge_break.XXXXXX") || exit 2
trap 'rm -rf -- "$dir"' EXIT
export CARGO_TARGET_DIR=$dir/target
export JIT_SUITES=makepad-render
g() { git -C "$dir/repo" -c user.name=merge-break -c user.email= -c commit.gpgsign=false "$@" > /dev/null; }
put() { mkdir -p "$dir/repo/$(dirname "$1")"; printf '%s\n' "$2" > "$dir/repo/$1"; }
# Stub the gate packages affected.py looks up. The suite uses shape, just as plan and tool do.
stubs="apps/stage:makepad-stage apps/scope:makepad-scope apps/sandbox:makepad-sandbox apps/fab:makepad-fab
  apps/synth:makepad-app-synth apps/apps/calculator:makepad-app-calculator platform:makepad-platform draw:makepad-draw
  examples/counter:makepad-example-counter story/web_export:makepad-story-web-export widgets/core:makepad-widgets-core
  libs/render:makepad-render"
members='"shape", "plan*", "tool"'
for p in $stubs; do
  put "${p%%:*}/Cargo.toml" "[package]
name = \"${p#*:}\"
version = \"0.1.0\"
edition = \"2021\""
  put "${p%%:*}/src/lib.rs" 'pub fn f() {}'
  members="$members, \"${p%%:*}\""
done
cat >> "$dir/repo/libs/render/Cargo.toml" <<'TOML'
[dependencies]
merge-break-shape = { path = "../../shape" }
TOML
put Cargo.toml "[workspace]
members = [$members]
resolver = \"2\""
# a user of the shape with no test target: the signature change leaves it behind
put tool/Cargo.toml '[package]
name = "merge-break-tool"
version = "0.1.0"
edition = "2021"

[lib]
test = false
doctest = false

[dependencies]
merge-break-shape = { path = "../shape" }'
put tool/src/lib.rs 'pub fn side(w: u32) -> u32 { merge_break_shape::area(w) }'
put shape/Cargo.toml '[package]
name = "merge-break-shape"
version = "0.1.0"
edition = "2021"'
put shape/src/lib.rs 'pub fn area(w: u32) -> u32 { w * w }'
put plan/Cargo.toml '[package]
name = "merge-break-plan"
version = "0.1.0"
edition = "2021"

[dependencies]
merge-break-shape = { path = "../shape" }'
put plan/src/lib.rs 'pub fn floor(w: u32) -> u32 { merge_break_shape::area(w) }

#[cfg(test)]
mod tests;'
put plan/src/tests.rs '#[test]
fn a_floor_of_one() { assert_eq!(super::floor(1), 1); }'
g init -q -b base && g add -A && g commit -q -m base
base=$(git -C "$dir/repo" rev-parse HEAD)
# the signature: two arguments, its callers outside tests follow
g checkout -q -b sig
put shape/src/lib.rs 'pub fn area(w: u32, h: u32) -> u32 { w * h }'
put plan/src/lib.rs 'pub fn floor(w: u32) -> u32 { merge_break_shape::area(w, w) }

#[cfg(test)]
mod tests;'
g commit -q -am sig
# a new test calling the old one
g checkout -q -b test "$base"
put plan/src/tests.rs '#[test]
fn a_floor_of_one() { assert_eq!(super::floor(1), 1); }

#[test]
fn an_area_of_two() { assert_eq!(merge_break_shape::area(2), 4); }'
g commit -q -am test
# a test's helper nothing uses
g checkout -q -b unused "$base"
put plan/src/tests.rs '#[test]
fn a_floor_of_one() { assert_eq!(super::floor(1), 1); }

const SIDE: u32 = 3;'
g commit -q -am unused
fail=""
gate() { # gate <label> <expect ok|fail> <rev>: land_gate.sh tests from the base at <rev>
  local out code
  g checkout -q "$3"
  out=$(cd "$dir/repo" && bash "$here/land_gate.sh" tests "$base" - 2>&1); code=$?
  case "$2" in
    ok) [ "$code" = 0 ] && echo "$out" | grep -q '^NODEGATE-OK' && ! echo "$out" | grep -q '^GATEUNIT warn' || { echo "$out" | tail -20; fail="$fail $1"; };;
    warned) [ "$code" = 1 ] && echo "$out" | grep -qx 'GATEUNIT fail tests merge-break-plan' && ! echo "$out" | grep -q '^GATEUNIT warn' \
        && echo "$out" | grep -q '^plan/src/tests.rs:[0-9]*:[0-9]*: warning: constant `SIDE` is never used' \
        || { echo "$out" | tail -20; fail="$fail $1"; };;
    fail) [ "$code" = 1 ] && echo "$out" | grep -qx 'GATEUNIT fail tests merge-break-plan' && ! echo "$out" | grep -q 'GATEUNIT fail tests merge-break-shape' \
        && echo "$out" | grep -q '^plan/src/tests.rs:[0-9]*:[0-9]*: error\[E0061\]' || { echo "$out" | tail -20; fail="$fail $1"; };;
  esac
}
deps() { # deps <label> <expect ok|fail> <rev>: land_gate.sh deps from the base at <rev>
  local out code
  g checkout -q "$3"
  out=$(cd "$dir/repo" && bash "$here/land_gate.sh" deps "$base" - 2>&1); code=$?
  case "$2" in
    ok) [ "$code" = 0 ] && echo "$out" | grep -q '^NODEGATE-OK deps' || { echo "$out" | tail -20; fail="$fail $1"; };;
    fail) [ "$code" = 1 ] && echo "$out" | grep -qx 'GATEUNIT fail cargo merge-break-tool' && ! echo "$out" | grep -q 'cargo merge-break-plan' \
        && echo "$out" | grep -q '^tool/src/lib.rs:[0-9]*:[0-9]*: error\[E0061\]' || { echo "$out" | tail -20; fail="$fail $1"; };;
  esac
}
gate sig-alone ok sig
deps sig-leaves-a-user fail sig
deps test-alone ok test
affected() { (cd "$dir/repo" && GATE_RETRY= python3 -I "$here/affected.py" "$base" -); }
# sig changes the suite's dependency; test changes only another caller of that dependency.
g checkout -q sig
out=$(affected) && grep -qxF "suite $JIT_SUITES" <<< "$out" || fail="$fail suite-not-reached-via-shape"
g checkout -q test
out=$(affected) && ! grep -q '^suite ' <<< "$out" || fail="$fail suite-reached-via-unrelated-caller"
if out=$(JIT_SUITES=missing-suite affected 2>&1) || ! grep -qw 'missing-suite' <<< "$out"; then
  fail="$fail missing-suite-not-reported"
fi
# A new workspace member has no manifest at the base. Select it without a git diagnostic.
g checkout -q -b new-crate "$base"
put plan-extra/Cargo.toml '[package]
name = "merge-break-plan-extra"
version = "0.1.0"
edition = "2021"'
put plan-extra/src/lib.rs 'pub fn f() {}'
g add plan-extra && g commit -q -m new-crate
affected > "$dir/affected" 2> "$dir/affected.err" || fail="$fail new-crate-selection"
if [ -s "$dir/affected.err" ]; then cat "$dir/affected.err"; fail="$fail new-crate-stderr"; fi
diff -u - "$dir/affected" <<'EXPECTED' || fail="$fail new-crate-output"
why files 2; changed: merge-break-plan-extra; affected gate packages: makepad-app-calculator; feature flips: -
jit no
devhub no
check makepad-app-calculator apps/apps/calculator
check merge-break-plan-extra plan-extra
tests merge-break-plan-extra plan-extra
present makepad-app-calculator apps/apps/calculator --no-default-features --features standalone
EXPECTED
gate test-alone ok test
gate unused-helper warned unused
g checkout -q -b merged sig
g merge -q --no-edit test || fail="$fail merge-conflict"
gate merged fail merged
if [ -n "$fail" ]; then echo "merge_break FAILED:$fail"; exit 1; fi
echo "merge_break: ok"
