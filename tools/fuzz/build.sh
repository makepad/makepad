#!/bin/sh
# Builds one package's fuzz test binary for a campaign (mode b of libs/fuzz): AddressSanitizer,
# SanitizerCoverage's inline 8-bit counters (read by libs/fuzz/src/cov.rs), debug assertions and
# overflow checks, in its own target directory, target/fuzz. Prints the test binary's path, and
# nothing else, on stdout.
#
#   tools/fuzz/build.sh <package> <test target | --lib>
#   bin=$(tools/fuzz/build.sh makepad-image-decode fuzz)   # cargo's output goes to stderr
#   MAKEPAD_FUZZ_ROLE=campaign MAKEPAD_FUZZ_SECONDS=1800 MAKEPAD_FUZZ_SEED=1 \
#     MAKEPAD_FUZZ_DIR=<scratch> "$bin" --exact fuzz_jpeg --nocapture --test-threads=1
#
# `--lib` builds the package's unit-test binary, for targets that live in src/ (makepad-town-core,
# makepad-town). Their names carry the module path, so `--exact` takes the full name that
# `"$bin" --list` prints, for example `link::tests::fuzz_link_feed`.
#
# Why a RUSTFLAGS build is right here: a second flag set means a second copy of every crate it
# builds, so it goes to target/fuzz and nowhere else, and only for the fuzzed packages' graphs
# (the widget stack among them for rich_text and makepad-town). `--target` keeps build scripts and proc
# macros uninstrumented. The first flags repeat the host tables of .cargo/config.toml, which
# RUSTFLAGS replaces. Incremental builds and many codegen units buy nothing for a campaign build
# and each codegen unit is a counter region, so it uses neither.
#
# On macOS, a graph that holds makepad-script builds without ASan's global redzones, in its own
# target directory, target/fuzz-noglobals. `script_manifest!` registers its statics in
# `__DATA,__mod_init_func`, ASan gives each a redzone there, and ld64 reads the redzone's slots
# as initializers with no target, so the link fails. Every other graph keeps the redzones: they
# are what catches a raw-pointer read past a static table, which is what aarch64-only code has.
set -eu

package=${1:?usage: tools/fuzz/build.sh <package> <test target | --lib>}
test_target=${2:?usage: tools/fuzz/build.sh <package> <test target | --lib>}
if [ "$test_target" = "--lib" ]; then
    name=lib
    executable='unittests src/lib\.rs'
    executable_main=$executable
else
    name=$test_target
    executable="tests/$test_target\.rs"
    # (a test that is a directory)
    executable_main="tests/$test_target/main\.rs"
fi

root=$(cd "$(dirname "$0")/../.." && pwd)
[ -n "$root" ] && [ -f "$root/Cargo.toml" ] || { echo "tools/fuzz/build.sh: no workspace root above $0" >&2; exit 1; }
host=$(rustc -vV | sed -n 's/^host: //p')
[ -n "$host" ] || { echo "tools/fuzz/build.sh: rustc names no host triple" >&2; exit 1; }

target_dir="$root/target/fuzz"
no_globals=""
case "$host" in
    *-apple-darwin)
        if (cd "$root" && cargo tree -p "$package" -e normal,dev --prefix none 2>/dev/null) | grep -q '^makepad-script '; then
            target_dir="$root/target/fuzz-noglobals"
            no_globals="-C llvm-args=-asan-globals=0"
            echo "tools/fuzz/build.sh: $package's graph holds makepad-script: built without ASan global redzones, in target/fuzz-noglobals" >&2
        fi ;;
esac
export CARGO_TARGET_DIR="$target_dir"
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
export RUSTC_BOOTSTRAP=1
export RUSTFLAGS="-C target-cpu=native -Z threads=8 -Z allow-features= \
-Z sanitizer=address \
-C passes=sancov-module -C llvm-args=-sanitizer-coverage-level=3 \
-C llvm-args=-sanitizer-coverage-inline-8bit-counters \
-C debug-assertions=on -C overflow-checks=on $no_globals"

cd "$root"
log="$CARGO_TARGET_DIR/build-$package-$name.log"
mkdir -p "$CARGO_TARGET_DIR"
if [ "$test_target" = "--lib" ]; then
    cargo test --release --target "$host" -p "$package" --lib --no-run 2>&1 | tee "$log" >&2
else
    cargo test --release --target "$host" -p "$package" --test "$test_target" --no-run 2>&1 | tee "$log" >&2
fi
bin=$(sed -n -e "s|^ *Executable $executable (\(.*\))\$|\1|p" -e "s|^ *Executable $executable_main (\(.*\))\$|\1|p" "$log" | tail -n 1)
case "$bin" in /*) ;; ?*) bin="$root/$bin" ;; esac
[ -n "$bin" ] && [ -x "$bin" ] || { echo "tools/fuzz/build.sh: cargo named no test binary for $package $test_target" >&2; exit 1; }
echo "$bin"
