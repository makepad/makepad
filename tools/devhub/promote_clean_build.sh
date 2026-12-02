#!/bin/bash
# Builds one exact commit in a clean export, with nothing from the node's own checkout around it.
# Run by `makepad devhub promote` as a job: promote_clean_build.sh <commit>
set -uo pipefail
sha=$1
root="${HOME}/.cache/makepad-promote-clean"
mkdir -p "$root" || exit 2
dir=$(mktemp -d "${root}/run.XXXXXX") || exit 2
cleanup() {
    if [ -n "${dir:-}" ] && [[ "$dir" == "${HOME}/.cache/makepad-promote-clean/run."* ]]; then
        rm -rf "$dir"
    fi
}
trap cleanup EXIT
if ! git archive "$sha" | tar -x -C "$dir"; then
    git -C "$HOME/makepad" archive "$sha" | tar -x -C "$dir" || exit 2
fi
cd "$dir" || exit 2
CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS="${MAKEPAD_CPU_CORES:-4}" CARGO_TARGET_DIR="$dir/target" nice -n 5 cargo build --release --workspace 2> "$dir/err.log"
code=$?
grep -E '^(warning|error)' "$dir/err.log" | sort | uniq -c | sort -nr | head -20
tail -2 "$dir/err.log"
warnings=$(grep -c '^warning' "$dir/err.log")
echo "warnings: $warnings exit: $code"
[ "$code" = 0 ] && [ "$warnings" = 0 ]
