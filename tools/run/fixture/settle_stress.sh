#!/bin/sh
# Stress test of compiler memory across settles (MEMSAFE.DESIGN.md; replaces zone_swap.sh/zone_stress.sh).
# Memory is freed only by its owner's Drop, never in bulk, so this checks the runtime side of that
# rule under the worst interleaving we can force: each package starts hidden and muted with
#   RELAX_SETTLE_STRESS=$PERIOD  a settle (settle_drop, retire, trim) every PERIOD ms while
#                                      compiles, O3 bursts and speculation run,
#   RELAX_ZAP=1                  every freed compiler / job-arena block filled with 0xcd,
#   RELAX_JOB_CHECK=1            a line for every job that left blocks in its job arena.
# Each package runs three times (RUNS), so every way a settle gives the front end's memory back runs:
#   v1 cold  a run on the legacy stores (RELAX_POOL_BACKEND=v1): its settle rebuild collects the
#            program again from its image,
#   v2 cold  a run on the pool, its cache empty: it keeps its front end, and fills the pool,
#   v2 warm  the same again: it starts from the pool, and its settle drops the front end it loaded
#            in between (dehydrates).
# Probes across the settles (the 2026-10-20 P0: inspect's records and a counted fn): `count $PROBE` is
# installed, removed and installed again three times before the first settle; after the settles the
# counted fn must keep counting, and rm + count again must work. Then a clean quit (exit status 0).
# A probe is a patch, and a patched run keeps its front end: the warm v2 run loads its front end by a count
# that matches no fn (a start that finds every body in the pool loads none), dehydrates, and then its probes
# go in (they load the front end again) and must keep counting over the settles that follow.
# The output may hold no fault, panic, abort or POISONED line; job-arena survivors are reported (they
# cost memory, not safety) and fail the run only with STRICT_JOBS=1.
# Run from the workspace root (the JIT and makepad-remote run through `cargo run --profile host`).
# PACKAGES (default "makepad-app-calculator"), PERIOD (ms, default 300), AFTER (seconds of stress after
# the first settle, default 8), WAIT (seconds to wait for the first frame / settle, default 90), the JIT runs
# through `cargo run --profile host`, RUNS (default "v1:cold v2:cold v2:warm"; a warm run follows its cold one).
# A v1 run passes only with at least one settle rebuild, a warm v2 run with at least one dehydration.
# Logs stay in a scratch directory under TMPDIR (removed on success unless KEEP=1); a failure's go to the
# lease's keep dir too (keep_logs.sh), which outlives the lease's scratch.
ROOT=$(pwd)
# the JIT through cargo: rebuilt when its sources changed, a ~0.2 s no-op otherwise (no binary path)
J="cargo run --profile host -q --manifest-path $ROOT/Cargo.toml -p makepad-run --bin makepad --"
JR="cargo run --profile host -q --manifest-path $ROOT/Cargo.toml -p makepad-remote --bin makepad-remote --"
PACKAGES=${PACKAGES:-makepad-app-calculator}
PERIOD=${PERIOD:-300}
AFTER=${AFTER:-8}
WAIT=${WAIT:-90}
# the probe runs on the UI thread once per drive request (`activity` is answered by imp::apply);
# `ui` no longer reaches app code: the HAL answers it from the semantics tree it holds
PROBE=${PROBE:-makepad_platform::remote::imp::apply}
DRIVE=${DRIVE:-activity}
RUNS=${RUNS:-v1:cold v2:cold v2:warm}
dir=$(mktemp -d "${TMPDIR:-/tmp}/settle_stress.XXXXXX") || exit 1
fails=0
k=0
for pkg in $PACKAGES; do
for run in $RUNS; do
    backend=${run%:*}; start=${run#*:}
    case $run in
        v1:*) freed="relax settle rebuild at"; freeing="settle rebuild" ;;
        *:warm) freed="relax pool: dehydrated"; freeing="dehydration" ;;
        *) freed=""; freeing="" ;;
    esac
    name="$pkg $backend $start"
    d=$dir/$pkg.$backend.$start; state=$dir/$pkg.$backend
    k=$((k + 1)); td=$dir/t$k
    mkdir -p "$d" "$state/home" "$td"
    MAKEPAD_HIDE_WINDOWS=1 MAKEPAD_MUTE=1 MAKEPAD_REMOTE=1 MAKEPAD_HOME="$state/home" TMPDIR="$td" \
        RELAX_POOL_BACKEND="$backend" RELAX_HOME="$state/runhome" RELAX_CACHE_DIR="$state/cache" MAKEPAD_WINDOW=1280x800@1 RELAX_VERBOSE=1 \
        RELAX_SETTLE_STRESS="$PERIOD" RELAX_ZAP=1 RELAX_JOB_CHECK=1 \
        $J run "$pkg" > "$d/run.log" 2>&1 &
    pid=$!
    : > "$d/fixture.log"
    ask() { TMPDIR="$td" $J inspect $pid "$@" as=json >> "$d/probes.log" 2>&1; }
    drive() { for r in 1 2 3; do TMPDIR="$td" $JR app $pid $DRIVE > /dev/null 2>&1; done; }
    hits() { TMPDIR="$td" $J inspect $pid probes as=json 2>/dev/null | grep -o '"hits":[0-9]*' | head -1 | cut -d: -f2; }
    settles() { grep -ac "relax mem: settle at" "$d/run.log"; }
    n=0
    until TMPDIR="$td" $J inspect $pid ping > /dev/null 2>&1 && grep -q "first frame at" "$d/run.log"; do
        n=$((n + 1)); [ $n -ge $((WAIT * 5)) ] && break
        kill -0 $pid 2>/dev/null || break
        sleep 0.2
    done
    probe() { for r in 1 2 3; do ask count "$PROBE"; drive; ask rm all; done; ask count "$PROBE"; }
    until_freed() {
        n=0
        until [ -z "$freed" ] || grep -aq "$freed" "$d/run.log"; do
            n=$((n + 1)); [ $n -ge $((WAIT * 5)) ] && break
            kill -0 $pid 2>/dev/null || break
            sleep 0.2
        done
    }
    drive
    case $run in *:warm) ask count no::such::fn_here; until_freed; probe; drive ;; *) probe ;; esac
    n=0
    until [ "$(settles)" -gt 0 ]; do
        n=$((n + 1)); [ $n -ge $((WAIT * 5)) ] && break
        kill -0 $pid 2>/dev/null || break
        sleep 0.2
    done
    s0=$(settles)
    if [ "$s0" -gt 0 ]; then
        h0=$(hits)
        i=0
        while [ $i -lt "$AFTER" ]; do drive; sleep 1; i=$((i + 1)); done
        # and the first that gives the front end back (a rebuild waits for the run's mid-run collected write)
        until_freed
        i=0
        while [ $i -lt 3 ]; do drive; sleep 1; i=$((i + 1)); done
        TMPDIR="$td" $J inspect $pid memory > "$d/memory.log" 2>&1
        h1=$(hits)
        ask rm all
        ask count "$PROBE"
        drive
        h2=$(hits)
        s1=$(settles)
        echo "settle_stress: settles ${s0} -> ${s1}; probe hits ${h0:-none} -> ${h1:-none}; reinstalled: ${h2:-none}" >> "$d/fixture.log"
        [ -n "$h0" ] && [ -n "$h1" ] && [ "$h1" -gt "$h0" ] || echo "settle_stress: $name: the counted fn stopped counting across the settles" >> "$d/fixture.log"
        [ -n "$h2" ] && [ "$h2" -gt 0 ] || echo "settle_stress: $name: count after the settles failed" >> "$d/fixture.log"
        [ "$s1" -gt "$s0" ] || echo "settle_stress: $name: no settle under stress after the first" >> "$d/fixture.log"
    else
        echo "settle_stress: $name: no settle within ${WAIT} s" >> "$d/fixture.log"
    fi
    alive=1
    kill -0 $pid 2>/dev/null || alive=0
    [ $alive = 1 ] && kill -TERM $pid
    wait $pid
    rc=$?
    why=
    [ $alive = 0 ] && why="$why died under the stress (status $rc);"
    [ $alive = 1 ] && [ $rc -ne 0 ] && why="$why exit status $rc;"
    fx=$(grep -aE "no settle|stopped counting|failed" "$d/fixture.log" | head -1)
    [ -n "$fx" ] && why="$why $fx;"
    bad=$(grep -aE "relax: fault|(^|[^[:alnum:]_])fault (at|in) |panicked|Segmentation|Bus error|SIGSEGV|SIGBUS|SIGILL|Aborted|POISONED|run monitor ended|state may be corrupt" "$d/run.log" | head -2)
    [ -n "$bad" ] && why="$why $bad;"
    jobs=$(grep -ac "^relax job:" "$d/run.log")
    frees=0; [ -n "$freed" ] && frees=$(grep -ac "$freed" "$d/run.log")
    # (the last deferral names the refusing check: a restore that failed says which one)
    [ -n "$freed" ] && [ "$frees" -eq 0 ] && why="$why no $freeing ($(grep -a 'settle rebuild deferred\|settle rebuild refused' "$d/run.log" | tail -1 | sed 's/^relax //' | cut -c1-600));"
    [ "${STRICT_JOBS:-0}" = 1 ] && [ "$jobs" -gt 0 ] && why="$why $jobs jobs left survivors;"
    if [ -z "$why" ]; then
        echo "settle_stress: $name: ok ($(grep -a 'settles' "$d/fixture.log" | cut -c16-);${freed:+ $frees $freeing(s);} $jobs jobs left survivors)"
    else
        echo "settle_stress: $name: FAIL:$why (logs $d/run.log, $d/fixture.log)"
        fails=$((fails + 1))
    fi
done
done
# a failure's logs outlive the lease's scratch (keep_logs.sh: copied to the master by the lease's holder)
if [ "$fails" -ne 0 ]; then
    if [ -n "${GATE_KEEP_RUN_DIR:-}" ]; then
        bash "$(dirname "$0")/keep_logs.sh" "$dir" "$GATE_KEEP_RUN_DIR" "fixture-settle-stress"
    else
        bash "$(dirname "$0")/keep_logs.sh" "$dir" "${dir##*/}"
    fi
fi
[ $fails -eq 0 ] && [ "${KEEP:-0}" != 1 ] && rm -rf "$dir"
exit $fails
