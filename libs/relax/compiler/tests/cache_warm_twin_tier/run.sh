#!/bin/bash
# usage: run.sh <makepad binary>: fill a fresh disk cache with one pass of the program (its startup
# image holds main's unverified code, which calls step's SPEC-V twin; late runs once after 300 ms:
# disk-cache code; one pass stays below O3, so the warm run has step's tier-up left to do), then a
# warm 4-s run (O3 trace), which must show:
# - step's code reaches O3: a prelinked twin was left without a count stub and with tier state 0, so
#   neither its calls nor its loop counters could tier it up (MICKEYGAP, 10-23);
# - mix (warm-image code naming the constant MIX_K) is inlined into it, not left a call (also when
#   step's first O3 build ran before mix's borrowck verdict: built again once it is, PGO6);
# - late (warm-cache code naming LATE_K) reaches O3: its own front named a constant nobody had
#   evaluated in the warm run, and the build bailed on it for the whole run (PGO5, 10-23);
# - TICKS' getter (a `#[thread_local]` static) reaches O3: lowering ahead asked the owner for its TLS
#   place and bailed every time (PGO6, 10-23).
# That is asked of the legacy stores (RELAX_POOL_BACKEND=v1, the default here). With RELAX_POOL_BACKEND=v2
# the warm run starts from the pool: its bodies count once the start went quiet (2 s) and get their O3
# baselines, which the next run starts with. step, late and TICKS' getter are held to that, over 8 s.
# Prints "cache_warm_twin_tier: ok" or "cache_warm_twin_tier: FAILED ...".
export RELAX_POOL_BACKEND=${RELAX_POOL_BACKEND:-v1}
H=$(cd "$(dirname "$0")" && pwd)
R=$1
C=$(mktemp -d "${TMPDIR:-/tmp}/tmp.XXXXXXXXXX")
chmod 700 "$C"
bad=""
run() { (cd "$H" && env "$@" RELAX_CACHE_DIR="$C/cache" RELAX_TARGET_DIR="$C/target" RELAX_STD="$H/../../std" "$R" run --verbose cache-warm-twin-tier); }
run PRELINK_ONCE=1 RELAX_O3_TRACE=1 > "$C/fill.log" 2>&1 || bad="$bad fill exit $?;"
grep -E "^O3b .*::step.* installed" "$C/fill.log" > /dev/null && bad="$bad the fill built step's O3 (the warm run would have nothing to tier up);"
if [ $RELAX_POOL_BACKEND = v2 ]; then
grep -E "^O3 done .*::(step|late|TICKS::__relax_tls_get): installed" "$C/fill.log" > /dev/null && bad="$bad the fill built O3 code (the warm run would have nothing to tier up);"
run TWIN_SECS=8 RELAX_O3_TRACE=1 > "$C/warm.log" 2>&1 || bad="$bad warm exit $?;"
grep -q "relax pool: mapped" "$C/warm.log" || bad="$bad warm run not started from the pool;"
grep -q "^cache_warm_twin_tier ticks 1 sum" "$C/warm.log" || bad="$bad no result line;"
for f in step late TICKS::__relax_tls_get; do
  grep -E "^O3 done .*::$f: installed" "$C/warm.log" > /dev/null || bad="$bad $f never reached O3 in the warm run ($(grep -c '^O3 done' "$C/warm.log") O3 installs);"
done
run TWIN_SECS=1 RELAX_O3_TRACE=1 > "$C/next.log" 2>&1 || bad="$bad next exit $?;"
grep -q "relax pool: mapped" "$C/next.log" || bad="$bad the run after the warm one not started from the pool;"
else
run RELAX_O3_TRACE=1 > "$C/warm.log" 2>&1 || bad="$bad warm exit $?;"
grep -q "prelinked" "$C/warm.log" || bad="$bad warm run not prelinked;"
grep -q "^cache_warm_twin_tier ticks 1 sum" "$C/warm.log" || bad="$bad no result line;"
grep -E "^O3b .*::step.* installed" "$C/warm.log" > /dev/null || bad="$bad step never reached O3 in the warm run ($(grep -c '^O3b' "$C/warm.log") O3 installs);"
# the "calls left" line after step's LAST install names the callees it still calls (a first build
# may leave mix a call while mix is unverified: step is built again once mix is verified)
grep -A3 -E "^O3b .*::step.* installed" "$C/warm.log" | grep "calls left" | tail -1 | grep -q "::mix\[" && bad="$bad mix (warm-image, names a constant) not inlined into step's O3 code;"
grep -E "^O3b .*::late.* installed" "$C/warm.log" > /dev/null || bad="$bad late (warm-cache, names a constant) never reached O3 in the warm run;"
grep -E "^O3b .*TICKS::__relax_tls_get.* installed" "$C/warm.log" > /dev/null || bad="$bad TICKS' getter (thread-local static) never reached O3: $(grep -m1 -E 'not made off the owner.*TICKS' "$C/warm.log");"
fi
if [ -z "$bad" ]; then echo "cache_warm_twin_tier: ok"; else echo "cache_warm_twin_tier: FAILED$bad"; fi
# the temp dir this script made (mktemp -d), nothing else
python3 - "$C" <<'PY'
import os, shutil, sys
c = sys.argv[1]
if os.path.dirname(c) and os.path.isdir(c) and not os.path.islink(c) and os.path.basename(c).startswith("tmp."):
    shutil.rmtree(c)
PY
# the verdict is the exit status too (the corpus reads that)
[ -z "$bad" ]
