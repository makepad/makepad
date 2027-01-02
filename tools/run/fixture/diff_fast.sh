#!/bin/sh
# diff_fast.sh: the Relax-vs-rustc differential net (fast tier, for the landing gate).
# Each program in tools/run/fixture/diff/*.rs (floats/trig, TLS + jump tables, struct copies, closures and
# iterators, async, panics/unwinding, integer overflow) is built once natively with `rustc -O --test` (cached by
# source hash + rustc version) and run under `makepad test` at O1 (RELAX_O1=always: the baseline code and its quick register allocator, no O3), as
# an app starts without O3 (base: O1 code while it starts, O2 code after, calling each other), at O2 alone
# (RELAX_O1=0: no function has baseline code) and at O3
# (RELAX_O3=1, call threshold 1, rounds with sleeps so the async O3 code is installed for later rounds).
# stdout lines `D ...`, the exit status and a checksum of them must equal the native run's.
# Prints `diff: N/N equal`, or per failing program a minimal diff, and exits 1.
# tools/run/fixture/known/*.rs run too: programs of known JIT bugs, counted apart until they pass.
# Usage (workspace root, (the JIT runs through `cargo run --profile host`)): tools/run/fixture/diff_fast.sh
# Env: the JIT runs through `cargo run --profile host`, DIFF_CACHE (native binaries; default $TMPDIR/diff_fast_cache),
# DIFF_PROGRAMS ("floats tls": only those), DIFF_SLEEP_MS (O3 round gap, default 250), DIFF_JOBS (default the
# lease's RELAX_JOBS, else 4), DIFF_CARGO_JOBS (default the lease's CARGO_BUILD_JOBS, else 6).
# Each makepad run gets a fresh home/cache dir, hidden and muted, and deleted afterwards.
# Package programs (library-backed, e.g. box3d): every package dir in DIFF_PKG_DIRS (default
# tools/run/fixture/diffpkg, plus apps/commercial/relax_tests when the commercial checkout is there) is
# built once with cargo --release (its default bin is named like the package); `<bin> --list` names its
# programs, each runs natively and as `makepad run --unattended <package> -- <program>` at the same
# tiers (unattended: a panic the program catches unwinds at once instead of parking for a decision), and
# its D lines and exit status must match. They show as `<package>~<program>`. DIFF_PKG_DIRS=none skips them.
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
# the JIT through cargo: rebuilt when its sources changed, a ~0.2 s no-op otherwise (no binary path)
J="cargo run --profile host -q --manifest-path $root/Cargo.toml -p makepad-run --bin makepad --"
M=$J
# the std tree of the checkout being tested: a makepad binary whose target dir is outside its tree otherwise
# looks for <target>/../src/libs/relax/compiler/std and every run exits 1 with no output
export RELAX_STD=${RELAX_STD:-$root/libs/relax/compiler/std}
cache=${DIFF_CACHE:-${TMPDIR:-/tmp}/diff_fast_cache}
jobs=${DIFF_JOBS:-${RELAX_JOBS:-4}}
# DIFF_TIERS: the JIT tiers (default "o1 base o2 o3"; `nocodegen`: RELAX_NO_CODEGEN=1,
# no machine code, every function in the threaded interpreter, arm64 Macs only: nocodegen_leg.sh)
difftiers=${DIFF_TIERS:-o1 base o2 o3}
sleepms=${DIFF_SLEEP_MS:-250}
# DIFF_VERIFY (default 1): every tier run verifies the RIR after each pass and after the rewrites
# past the pipeline (instrument, web32, backend rewrites, split_loops); a broken function is an
# ICE naming the pass, so the program's output differs (JITSAFE 19). DIFF_VERIFY=0: off.
verify=; [ "${DIFF_VERIFY:-1}" = 0 ] || verify=RELAX_VERIFY_PASSES=1
# DIFF_VERIFY_SEM=1 (or RELAX_VERIFY_SEM=1 in the environment; default off, a scheduled leg): every
# tier run also proves that the checked passes keep what each function computes (relax-backend
# verify_sem.rs; no clock in its budget, so a loaded box gives the same verdicts). The runs' counts
# are summed into one `verify_sem:` line per pass and the leg fails on any counterexample (an idle O3
# build that hits one is only parked, so the program's output need not differ) and on a run that
# printed no counts (but at o1, whose baseline code may run no checked pass at all).
# DIFF_VERIFY_SEM=0 turns it off whatever the environment says.
sem=${DIFF_VERIFY_SEM:-${RELAX_VERIFY_SEM:-0}}
unset RELAX_VERIFY_SEM
export DIFF_VERIFY_SEM=$sem
[ "$sem" = 0 ] || verify="$verify RELAX_VERIFY_SEM=$sem"
# (a --job run gets the parent's work dir: no dir of its own, which every job left behind empty)
[ "${1:-}" = "--job" ] || { work=$(mktemp -d "${TMPDIR:-/tmp}/diff_fast.XXXXXX") || exit 2; }
mkdir -p "$cache"
progs=${DIFF_PROGRAMS:-$(cd "$here/diff" && ls *.rs | sed 's/\.rs$//')}
known=${DIFF_KNOWN:-$(ls "$here/known" 2>/dev/null | sed -n 's/\.rs$//p')}
rv=$(rustc -V)
# the JIT binary `cargo run` starts, where the runs' evidence looks: an arm64 leg's two package runs
# could not start it, their restart parent's spawn of its path said ENOENT (11-22), and nothing said
# what had removed or replaced it. `diff bin <phase>:` lines give its identity at each phase: a
# remove and re-link, or another file in its place, changes its folder's mtime (a package run's own
# hard link of it in its run dir changes only its ctime), and a run that could not start it keeps
# what held its target dir right then (`diff enoent`)
jitbin=${CARGO_TARGET_DIR:-$root/target}
case $jitbin in /*) ;; *) jitbin=$root/$jitbin ;; esac
jitbin=$jitbin/host/makepad
[ -e "$jitbin" ] || [ ! -e "$jitbin.exe" ] || jitbin=$jitbin.exe
# a file's inode, links, size, mtime and ctime (GNU stat, else BSD's)
binid() {
    stat -c 'inode %i links %h size %s mtime %Y ctime %Z' "$1" 2>/dev/null \
        || stat -f 'inode %i links %l size %z mtime %m ctime %c' "$1" 2>/dev/null || echo missing
}
binline() {
    echo "diff bin $1: at $(date -u +%s) $(binid "$jitbin"), folder mtime $(stat -c %Y "${jitbin%/*}" 2>/dev/null || stat -f %m "${jitbin%/*}" 2>/dev/null)"
}
# after a run ($1: its output's path) that could not start the JIT binary (cargo's exec or a restart
# parent's spawn: no such file): the binary, its folder, the processes of cargo, rustc and a linker
# and those naming the target dir, the folder's open files, and the disk (a box's reclaim runs when
# it is low: the master's disk records say when), in $1.held
enoent() {
    grep -aq 'cannot start\|could not execute process' "$1.err" 2>/dev/null && grep -aq 'No such file or directory' "$1.err" || return 0
    t=${jitbin%/host/*}
    {
        echo "at $(date -u +%s) the binary: $(binid "$jitbin")"
        ls -lia "${jitbin%/*}" 2>&1 | head -24
        echo "processes of cargo, rustc and a linker, and those naming $t:"
        ps axww -o pid,ppid,etime,command 2>/dev/null | grep -E "cargo|rustc|/ld |ld64|$t" | grep -v ' grep ' | cut -c1-240 | head -40
        if command -v lsof > /dev/null; then echo "open in ${jitbin%/*}:"; lsof -n +d "${jitbin%/*}" 2>/dev/null | cut -c1-200 | head -20; fi
        echo "disk: $(df -k "$t" 2>/dev/null | tail -1)"
    } > "$1.held" 2>&1
}
export M here root cache work sleepms rv verify jitbin
# one job: native build (cached) + native run, or a tier run. $1 = program, $2 = native|o1|base|o2|o3
job() {
    p=$1; k=$2; src=$here/diff/$p.rs; [ -f "$src" ] || src=$here/known/$p.rs; out=$work/$p.$k
    case $p in *~*) pkgjob "${p%%~*}" "${p#*~}" "$k"; return ;; esac
    case $k in
    native)
        h=$(printf '%s' "$rv" | cat - "$src" | cksum | tr -d " ")
        bin=$cache/$p.$h
        if [ ! -x "$bin" ]; then
            # a program with #![feature(..)] (nightly APIs such as core::intrinsics::simd) builds with
            # RUSTC_BOOTSTRAP=1 on the rustc side only
            boot=; grep -q '^#!\[feature' "$src" && boot=1
            env ${boot:+RUSTC_BOOTSTRAP=1} nice -n 10 rustc --edition 2021 -O --test "$src" -o "$bin.tmp" > "$out.build" 2>&1 || { echo "native build failed: $(head -5 "$out.build")" > "$out.raw"; echo 99 > "$out.rc"; return; }
            mv "$bin.tmp" "$bin"
        fi
        DIFF_SLEEP_MS=0 "$bin" --nocapture --test-threads=1 > "$out.raw" 2> "$out.err"
        echo $? > "$out.rc" ;;
    *)
        d=$work/$p.$k.home; mkdir -p "$d/home" "$d/tmp"
        case $k in
        o1) tier="RELAX_O1=always RELAX_O3=0"; ms=0 ;;
        base) tier="RELAX_O3=0"; ms=0 ;;
        o2) tier="RELAX_O1=0 RELAX_O3=0"; ms=0 ;;
        nocodegen) tier="RELAX_NO_CODEGEN=1"; ms=0 ;;
        *) tier="RELAX_O3=1"; ms=$sleepms ;;
        esac
        env $tier RELAX_O3_CALLS=1 DIFF_SLEEP_MS=$ms $verify \
            MAKEPAD_HIDE_WINDOWS=1 MAKEPAD_MUTE=1 MAKEPAD_HOME="$d/home" TMPDIR="$d/tmp" \
            RELAX_HOME="$d/runhome" RELAX_CACHE_DIR="$d/cache" \
            nice -n 10 $M test "$src" > "$out.raw" 2> "$out.err"
        echo $? > "$out.rc"
        enoent "$out"
        rm -r "$d" ;;
    esac
}
# one package-program job: $1 package, $2 program, $3 native|o1|base|o2|o3 (the native binary is built already)
pkgjob() {
    pkg=$1; prog=$2; k=$3; out=$work/$pkg~$prog.$k
    case $k in
    native)
        DIFF_SLEEP_MS=0 "$pkgtarget/release/$pkg" "$prog" > "$out.raw" 2> "$out.err"
        echo $? > "$out.rc" ;;
    *)
        d=$work/$pkg~$prog.$k.home; mkdir -p "$d/home" "$d/tmp"
        case $k in
        o1) tier="RELAX_O1=always RELAX_O3=0"; ms=0 ;;
        base) tier="RELAX_O3=0"; ms=0 ;;
        o2) tier="RELAX_O1=0 RELAX_O3=0"; ms=0 ;;
        nocodegen) tier="RELAX_NO_CODEGEN=1"; ms=0 ;;
        *) tier="RELAX_O3=1"; ms=$sleepms ;;
        esac
        (cd "$root" && env $tier RELAX_O3_CALLS=1 DIFF_SLEEP_MS=$ms $verify MAKEPAD_HAL_BACKEND=headless \
            MAKEPAD_HIDE_WINDOWS=1 MAKEPAD_MUTE=1 MAKEPAD_HOME="$d/home" TMPDIR="$d/tmp" \
            RELAX_HOME="$d/runhome" RELAX_CACHE_DIR="$d/cache" \
            nice -n 10 $M run --quiet --unattended "$pkg" -- "$prog") > "$out.raw" 2> "$out.err"
        echo $? > "$out.rc"
        enoent "$out"
        rm -r "$d" ;;
    esac
}
pkgtarget=${DIFF_PKG_TARGET:-$root/target}
case $pkgtarget in /*) ;; *) pkgtarget=$PWD/$pkgtarget ;; esac
export pkgtarget
if [ "$1" = "--job" ]; then work=$2; job "$3" "$4"; exit 0; fi
# package programs: build each package (one cargo run per package, the workspace target dir), list its programs
pkgdirs=${DIFF_PKG_DIRS:-$here/diffpkg $root/apps/commercial/relax_tests}
[ "$pkgdirs" = none ] && pkgdirs=
binline start
pkgprogs=; pkgfail=
for dir in $pkgdirs; do
    [ -f "$dir/Cargo.toml" ] || continue
    pkg=$(sed -n 's/^name = "\(.*\)"$/\1/p' "$dir/Cargo.toml" | head -1)
    if ! (cd "$root" && CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=$pkgtarget nice -n 10 cargo build --release -q -p "$pkg" --bin "$pkg" -j "${DIFF_CARGO_JOBS:-${CARGO_BUILD_JOBS:-6}}") > "$work/$pkg.build" 2>&1; then
        # loud, never a smaller count: a package that does not build drops all its programs (the 10-30 "48/51" gates
        # on a node were relax-commercial-tests failing to build against a skewed makepad/commercial pair, its 3 error
        # lines counted as programs and the reason cut off by the gate's tail -1)
        pkgfail="${pkgfail}HARNESS ERROR: package $pkg ($dir) did not build natively, none of its programs ran:
$(grep -E -m8 -A3 '^error' "$work/$pkg.build" | cut -c1-240)
"; continue
    fi
    for prog in $("$pkgtarget/release/$pkg" --list); do pkgprogs="$pkgprogs $pkg~$prog"; done
done
binline "after the package build"
# the programs $2 of phase $1, each natively and at each tier, then the binary: the file programs,
# then the package programs, whose `makepad run` starts the binary again by its path from its
# restart parent (GNU xargs runs its command once on no input: an empty list starts nothing)
phase() {
    [ -z "$(echo $2)" ] || for p in $2; do for k in native $difftiers; do echo "$p $k"; done; done | xargs -P "$jobs" -n 2 "$0" --job "$work"
    binline "after the $1"
}
phase "file programs" "$progs $known"
phase "package programs" "$pkgprogs"
for f in "$work"/*.held; do
    [ -f "$f" ] || continue
    r=${f##*/}; echo "diff enoent ${r%.held}:"; sed 's/^/diff enoent   /' "$f"
done
# how a run ended: its exit status, or the signal that killed it (the JIT runs through cargo run,
# which execs it: a signal N shows as 128+N, N at most 64)
how() {
    case $1 in
    '') echo "no exit status" ;;
    129|1[3-8][0-9]|19[0-2]) echo "killed by signal $(($1 - 128)) (SIG$(kill -l $(($1 - 128)) 2>/dev/null))" ;;
    *) echo "exit $1" ;;
    esac
}
# the end of a run's stderr: its panic or error lines, else its last lines (a test's compile errors
# and panics are on its stdout: the raw output's are shown too)
errtail() {
    grep -a -v '^\s*$' "$1" 2>/dev/null | grep -a -m3 -i 'panic\|error\|abort\|cannot\|overflow\|signal\|fault' | cut -c1-240 | grep . \
        || grep -a -v '^\s*$' "$1" 2>/dev/null | tail -3 | cut -c1-240
}
check() {
    p=$1; fail=
    sed -n 's/^test [A-Za-z0-9_:]* \.\.\. //; /^D /p' "$work/$p.native.raw" > "$work/$p.native.d"
    nrc=$(cat "$work/$p.native.rc" 2>/dev/null); [ -s "$work/$p.native.d" ] || fail="native run produced no D lines (rc $nrc): $(head -3 "$work/$p.native.raw" | cut -c1-200)"
    sum=$(cksum < "$work/$p.native.d")
    for k in $difftiers; do
        [ -n "$fail" ] && break
        sed -n 's/^test [A-Za-z0-9_:]* \.\.\. //; /^D /p' "$work/$p.$k.raw" > "$work/$p.$k.d"
        rc=$(cat "$work/$p.$k.rc" 2>/dev/null)
        if [ "$rc" != "$nrc" ] && [ ! -s "$work/$p.$k.d" ] && ! grep -aq . "$work/$p.$k.raw"; then
            # makepad itself failed (no std, bad binary, crash before main): not a codegen difference
            fail="HARNESS ERROR: $p at tier $k: makepad $(how "$rc") with no output: $(grep -a -m1 . "$work/$p.$k.err" | cut -c1-240)"
            harness=1
        elif ! cmp -s "$work/$p.native.d" "$work/$p.$k.d"; then
            fail="$p at tier $k: stdout differs from rustc (cksum native $sum, $k $(cksum < "$work/$p.$k.d")); $k $(how "$rc") (native $(how "$nrc"))
$(diff "$work/$p.native.d" "$work/$p.$k.d" | head -8 | cut -c1-240)
$(grep -a -m3 'compile error\|internal compiler error\|panicked at' "$work/$p.$k.raw" | cut -c1-240)
$(errtail "$work/$p.$k.err")"
        elif [ "$rc" != "$nrc" ] || { case $p in *~*) false ;; *) ! grep -aq '[1-9][0-9]* passed; 0 failed' "$work/$p.$k.raw" ;; esac; }; then
            fail="$p at tier $k: $(how "$rc") (native $(how "$nrc")) or test failed: $(grep -a 'test result\|panicked' "$work/$p.$k.raw" | head -2 | cut -c1-200)"
        fi
    done
}
ok=0; n=0; bad=$pkgfail; kfail=0; kfixed=; harness=
[ -n "$pkgfail" ] && harness=1
for p in $progs $pkgprogs; do
    n=$((n + 1)); check "$p"
    if [ -z "$fail" ]; then ok=$((ok + 1)); else bad="$bad$fail
"; fi
done
for p in $known; do
    check "$p"
    if [ -z "$fail" ]; then kfixed="$kfixed $p"; else kfail=$((kfail + 1)); fi
done
[ -n "$kfixed" ] && echo "diff: known-failing programs now pass, git mv them from known/ to diff/:$kfixed"
# per tier: programs whose D lines and exit status equal the native run's (each tier on its own)
tiers=
for k in $difftiers; do
    t=0; tn=0
    for p in $progs $pkgprogs; do
        tn=$((tn + 1))
        [ -s "$work/$p.native.d" ] || continue
        sed -n 's/^test [A-Za-z0-9_:]* \.\.\. //; /^D /p' "$work/$p.$k.raw" > "$work/$p.$k.d"
        cmp -s "$work/$p.native.d" "$work/$p.$k.d" && [ "$(cat "$work/$p.$k.rc" 2>/dev/null)" = "$(cat "$work/$p.native.rc" 2>/dev/null)" ] && t=$((t + 1))
    done
    tiers="$tiers $k $t/$tn"
done
# the runs' verify_sem counts, summed per pass; a counterexample with the start of its message
sembad=
if [ "$sem" != 0 ]; then
    semruns=0
    for p in $progs $pkgprogs $known; do for k in $difftiers; do
        semruns=$((semruns + 1)); e=$work/$p.$k.err
        [ "$k" = o1 ] || grep -aq '^verify_sem: total ' "$e" || sembad="${sembad}verify_sem: $p at tier $k printed no counts ($(how "$(cat "$work/$p.$k.rc" 2>/dev/null)"))
"
        # (by its message too: the run may end before it prints its counts)
        grep -aqE '^verify_sem: total .* counterexample=[1-9]|RELAX_VERIFY_SEM: pass .* changed what' "$e" "$work/$p.$k.raw" && sembad="${sembad}verify_sem: COUNTEREXAMPLE in $p at tier $k: $(grep -a -h -m1 'changed what' "$e" "$work/$p.$k.raw" | cut -c1-600)
"
    done; done
    cat "$work"/*.err | awk -v runs=$semruns '
        /^verify_sem: (pass=[^ ]+|total) proved=/ {
            if (!($2 in seen)) { seen[$2] = 1; order[++n] = $2 }
            for (i = 3; i <= NF; i++) { split($i, kv, "="); if (!(($2, kv[1]) in sum)) keys[$2] = keys[$2] " " kv[1]; sum[$2, kv[1]] += kv[2] }
        }
        END {
            for (i = 1; i <= n; i++) if (order[i] != "total") line(order[i])
            line("total")
        }
        function line(p,   k, m, j) {
            printf "verify_sem: %s", p; m = split(keys[p], k, " ")
            for (j = 1; j <= m; j++) printf " %s=%d", k[j], sum[p, k[j]]
            if (p == "total") printf " runs=%d", runs
            print ""
        }'
    skipped=$(cat "$work"/*.err | grep -ac '^\[o3-baseline\] skipped')
    [ "$skipped" = 0 ] || echo "verify_sem: $skipped O3 builds stopped by their time or memory limit (their later passes are not counted)"
fi
echo "diff tiers:$tiers"
echo "diff programs: $(echo $progs | wc -w | tr -d ' ') files, $(echo $pkgprogs | wc -w | tr -d ' ') package ($(for dir in $pkgdirs; do [ -f "$dir/Cargo.toml" ] && printf '%s ' "${dir#$root/}"; done))"
rm -r "$work"
[ -n "$harness" ] && { printf '%s' "$bad$sembad"; echo "diff: HARNESS ERROR (makepad runs failed without output; see above)"; exit 2; }
[ -n "$sembad" ] && { printf '%s' "$bad$sembad"; echo "diff: $ok/$n equal, verify_sem FAILED"; exit 1; }
if [ $ok = $n ]; then echo "diff: $ok/$n equal (known failing: $kfail)"; exit 0; fi
printf '%s' "$bad"
echo "diff: $ok/$n equal (known failing: $kfail)"
exit 1
