#!/bin/sh
# One campaign round (mode b of libs/fuzz): builds each package's fuzz binary once with
# tools/fuzz/build.sh, then runs every named target's campaign at the same time. While they run,
# each target's FUZZ-STATS line (one a minute) is printed as it comes, wherever it sits in a line
# (libtest may print its own `test <name> ... ` first), so the round's log grows
# all the way through. At the end it prints, per target, its exit, its last stats line, its
# FUZZ-FINDING lines and its directory.
#
#   tools/fuzz/round.sh <seconds> <first seed> <package>:<test target | --lib>:<target>[,<target>..] ..
#   tools/fuzz/round.sh 1800 31 makepad-image-decode:fuzz:jpeg,png makepad-town-core:--lib:tlv,route
#
# A target is the part of its test's name after `fuzz_`, or, when no `fuzz_` test has that name, a
# whole test name; a lib target's module path is looked up with --list. Target k (from 0, in the
# order given) runs with seed <first seed> + k in target/fuzz/round/<package>.<target>, which the
# next round with that target replaces.
# A package that does not build, or names a target it lacks, is recorded in the summary (exit=build,
# exit=missing) and the round goes on with the others.
# Exit: 3 when a target reported a finding, 1 when one failed otherwise, else 0.
set -eu

usage() { echo "usage: tools/fuzz/round.sh <seconds> <first seed> <package>:<test target | --lib>:<target>[,<target>..] .." >&2; exit 1; }
[ $# -ge 3 ] || usage
seconds=$1
seed=$2
shift 2

root=$(cd "$(dirname "$0")/../.." && pwd)
[ -n "$root" ] && [ -f "$root/Cargo.toml" ] || { echo "tools/fuzz/round.sh: no workspace root above $0" >&2; exit 1; }
cd "$root"
rounds="$root/target/fuzz/round"
mkdir -p "$rounds"
# One plan per round, so two rounds in one checkout keep their own.
plan="$rounds/plan.$$"
: > "$plan"
commit=$(git rev-parse --short HEAD 2>/dev/null || echo unknown)
rustc_version=$(rustc -V | cut -d' ' -f2)

# Build everything first, so no campaign runs beside a build.
for spec in "$@"; do
    package=${spec%%:*}
    rest=${spec#*:}
    test_target=${rest%%:*}
    targets=${rest#*:}
    [ "$rest" != "$spec" ] && [ "$targets" != "$rest" ] && [ -n "$package" ] && [ -n "$test_target" ] && [ -n "$targets" ] || usage
    if ! bin=$(tools/fuzz/build.sh "$package" "$test_target"); then
        echo "tools/fuzz/round.sh: $package $test_target did not build; its targets are skipped" >&2
        for target in $(echo "$targets" | tr ',' ' '); do echo "$package.$target - build" >> "$plan"; done
        continue
    fi
    for target in $(echo "$targets" | tr ',' ' '); do
        tests=$("$bin" --list 2>/dev/null | sed -n 's/: test$//p')
        # The `fuzz_` name first, so a plain test with the same name is never run as the target.
        name=$(printf '%s\n' "$tests" | grep -E "(^|::)fuzz_$target\$" | head -n 1 || true)
        [ -n "$name" ] || name=$(printf '%s\n' "$tests" | grep -E "(^|::)$target\$" | head -n 1 || true)
        if [ -z "$name" ]; then
            echo "tools/fuzz/round.sh: $package $test_target has no test fuzz_$target or $target; skipped" >&2
            echo "$package.$target - missing" >> "$plan"
            continue
        fi
        echo "$package.$target $name $bin" >> "$plan"
    done
done

k=0
pids=""
while read -r label name bin; do
    out="$rounds/$label"
    : "${out:?}"
    rm -rf "$out" "$out.log" "$out.exit"
    # A skipped target keeps its seed number, so the others' seeds do not move.
    if [ "$name" = - ]; then echo "$bin" > "$out.exit"; k=$((k + 1)); continue; fi
    mkdir -p "$out"
    {
        { status=0
          MAKEPAD_FUZZ_ROLE=campaign MAKEPAD_FUZZ_SECONDS="$seconds" MAKEPAD_FUZZ_SEED=$((seed + k)) \
          MAKEPAD_FUZZ_DIR="$out" MAKEPAD_FUZZ_COMMIT="$commit" MAKEPAD_FUZZ_RUSTC="$rustc_version" \
            "$bin" --exact "$name" --nocapture --test-threads=1 < /dev/null 2>&1 || status=$?
          echo "$status" > "$out.exit"; } | tee "$out.log" |
            awk -v label="$label" '/FUZZ-STATS/ { sub(/^.*FUZZ-STATS/, "FUZZ-STATS"); print "[" label "] " $0; fflush() }'
    } &
    pids="$pids $!"
    k=$((k + 1))
done < "$plan"
for pid in $pids; do wait "$pid" || true; done

code=0
while read -r label name bin; do
    out="$rounds/$label"
    status=$(cat "$out.exit" 2>/dev/null || echo none)
    echo "== $label exit=$status dir=$out"
    grep -oE 'FUZZ-STATS.*' "$out.log" 2>/dev/null | tail -n 1 || true
    grep -oE 'FUZZ-FINDING.*' "$out.log" 2>/dev/null || true
    case "$status" in
        0) ;;
        3) code=3 ;;
        *) [ "$code" = 3 ] || code=1 ;;
    esac
done < "$plan"
rm -f "$plan"
exit "$code"
