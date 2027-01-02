#!/bin/bash
# Check the suite verdict against the result lines and exit status of one runner.
here=$(cd "$(dirname "$0")" && pwd)
log=$(mktemp -d "${TMPDIR:-/tmp}/jit_suites.XXXXXX") || exit 2
trap 'rm -rf -- "${log:?}"' EXIT
. <(sed -n '/^TP=/p; /^proven()/p; /^unit_line()/p; /^step_fail()/,/^}/p; /^known_red()/p; /^gate_mark()/,/^}/p; /^watch_hung()/,/^}/p; /^test_failures()/,/^}/p; /^step_jit_suites()/,/^}/p' "$here/land_gate.sh")
JIT_SUITES=fixture-suite
GATE_PROVEN=
B=runner
error="error: package ID specification 'fixture-suite' did not match any packages"
runner() {
  case "$sample" in
    empty) echo 'test result: ok. 0 passed; 0 failed';;
    abort) echo 'test result: ok. 5 passed; 0 failed'; return 101;;
    multiple) echo 'test result: ok. 3 passed; 0 failed'; echo 'test result: ok. 4 passed; 0 failed';;
    missing) echo "$error" >&2; return 101;;
    mixed) echo 'test result: FAILED. 1 passed; 1 failed'; echo 'test result: ok. 4 passed; 0 failed';;
  esac
}
# The verdict reads the watched runner's combined output and status.
watched() { local out=$1; shift; "$@" > "$out" 2>&1; }
broken=""
check() {
  local sample=$1 verdict=$2 message=$3 fail="" expected="" mark=""
  if [ "$verdict" = fail ]; then expected=" jit-suite:$JIT_SUITES"; fi
  if [ "$mode" = fast ]; then mark="GATEUNIT $verdict suite $JIT_SUITES"
  elif [ "$verdict" = fail ]; then mark="GATESTEP fail jit-suite:$JIT_SUITES"; fi
  step_jit_suites > "$log/verdict" 2>&1
  if [ "$fail" != "$expected" ] || ! grep -Fq "jit suite $JIT_SUITES: $message" "$log/verdict" ||
      { [ -n "$mark" ] && ! grep -Fxq "$mark" "$log/verdict"; }; then
    echo "$mode $sample: expected $verdict ($message), got fail='$fail'"
    cat "$log/verdict"
    broken="$broken $mode/$sample"
  fi
}
for mode in fast full-b; do
  check empty fail 'ran no tests'
  check abort fail 'exit 101 after 1 ok binary'
  check multiple ok 'ok. 7 passed in 2 binaries'
  check missing fail "no result ($error)"
  check mixed fail 'test result: FAILED.'
done
if [ -n "$broken" ]; then echo "jit_suites FAILED:$broken"; exit 1; fi
echo "jit_suites: ok"
