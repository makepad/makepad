#!/bin/bash
# tools/run/host/build.sh: the `makepad` JIT binary (Relax + makepad run) built for speed on the machine
# that runs it: Cargo.toml [profile.host] (opt-level 3, codegen-units 16, LTO within each crate) + -Ctarget-cpu=native,
# optionally with PGO. The result and its tiny makepad-launcher companion are installed at target/host/.
# target/release stays the distributable build and the one every gate, A/B and timing series uses.
#
#   build.sh plain           host profile + native cpu
#   build.sh gen  <dir>      instrumented build (-Cprofile-generate=<dir>), for train.sh
#                            (with --cfg makepad_profile_runtime: the JIT's exit, which skips the C library's
#                            exit handlers, writes the profile runtime's counts itself)
#   build.sh use  <profdata> PGO build from a merged profile
#   build.sh pgo             gen -> train.sh -> llvm-profdata merge -> use, in one go
#
# Env: HOST_OUT       installed binary (default <root>/target/host/makepad; gen: <root>/target/host/makepad-gen),
#                     with makepad-launcher installed in the same directory
#      HOST_CPU       -Ctarget-cpu (default native; a distributable host build would name a cpu)
#      HOST_JOBS      cargo -j (default 4)
#      HOST_SYMBOL_ORDER  set to 0 to skip the optional ordered link on macOS and Linux
#      HOST_TARGET_DIR  cargo target dir (default <root>/target/hostbuild-<mode>: each flavour keeps its own,
#                     RUSTFLAGS differ between them)
#      HOST_PGO_DIR   pgo work dir (raw profiles, merged profile; default <root>/local/hostopt/<triple>)
#      HOST_SIGN      set to 0 to leave both binaries as the linker signed them on macOS
#
# On macOS, with the local identity "makepad local signing" (tools/macos/make-signing-identity.sh) or a
# MAKEPAD_SIGN_IDENTITY, makepad and makepad-launcher are signed as nl.makepad.host and nl.makepad.launcher
# (tools/macos/sign-app.sh: no Hardened Runtime, so the JIT maps code as before). Their designated
# requirement is then the same for every build, so Keychain and privacy grants survive a rebuild. Without
# such an identity, or when signing fails (a locked keychain on a headless box), the binaries stay as the
# linker signed them: signing never fails the build.
#
# The flags go through --target <host triple>, so build scripts and proc macros are built plain (they are
# neither instrumented nor profiled). Release-class build, CARGO_INCREMENTAL=0, nice.
#
# When to retrain (build.sh pgo): a new rustc (the profile's function hashes follow the compiler), or large
# changes to Relax / makepad run. A stale profile only loses gains (unmatched functions are optimised as if
# unprofiled); it never changes behaviour.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
mode=${1:-plain}
triple=$(rustc -vV | sed -n 's/^host: //p')
cpu=${HOST_CPU:-native}
jobs=${HOST_JOBS:-4}
pgo_dir=${HOST_PGO_DIR:-$root/local/hostopt/$triple}
export CARGO_INCREMENTAL=0

profdata_tool() {
    local t
    t="$(rustc --print sysroot)/lib/rustlib/$triple/bin/llvm-profdata"
    [ -x "$t" ] || t=$(command -v llvm-profdata || true)
    [ -n "$t" ] && [ -x "$t" ] || { echo "build.sh: no llvm-profdata (rustup component add llvm-tools)" >&2; exit 2; }
    # the merged profile must be written by the LLVM major version rustc uses
    local want have
    want=$(rustc -vV | sed -n 's/^LLVM version: \([0-9]*\).*/\1/p')
    have=$("$t" --version | sed -n 's/.*LLVM version \([0-9]*\).*/\1/p' | head -1)
    [ "$want" = "$have" ] || { echo "build.sh: $t is LLVM $have, rustc uses LLVM $want" >&2; exit 2; }
    echo "$t"
}

# Only the final makepad link takes an order file. Probe rustc's actual driver
# first: e.g. having ld.lld installed says nothing about which linker cc uses.
order_text() {
    local td=$1
    shift
    [ "${HOST_SYMBOL_ORDER:-1}" != 0 ] || return 0
    local file="$td/symbol_order.txt" flags=()
    case $triple in
        *-linux-*) flags=("-Clink-arg=-Wl,--symbol-ordering-file=$file" -Clink-arg=-Wl,--no-warn-symbol-ordering) ;;
        *-apple-darwin) flags=("-Clink-arg=-Wl,-order_file,$file") ;;
        *) return 0 ;;
    esac
    command -v nm >/dev/null || return 0
    # Cargo can override the default linker independently of rustc.
    local linker
    linker=$(echo "CARGO_TARGET_${triple}_LINKER" | tr '[:lower:]-' '[:upper:]_')
    [ -z "${!linker:-}" ] || return 0
    : > "$file" || return 0
    if ! echo 'fn main() {}' | rustc --target "$triple" --crate-name order_check - -o "$td/order_check" "${flags[@]}" 2>"$td/order_check.log" ||
        [ -s "$td/order_check.log" ]; then
        echo "build.sh: linker does not support quiet text ordering"
        return 0
    fi
    # Preserve address order within groups. Rust hashes vary by build, so
    # use the names from this very link, once each, including local text.
    if ! LC_ALL=C nm -n "$td/$triple/host/makepad" | LC_ALL=C awk '
        NR == FNR {
            if ($1 == "hot") hot[++n] = $2
            if ($1 == "cold") cold = $2
            next
        }
        NF == 3 && $2 ~ /^[tT]$/ && !seen[$3]++ {
            for (i = 1; i <= n && $3 !~ hot[i]; i++) {}
            if ($3 ~ cold) i = n + 2
            group[i, ++count[i]] = $3
        }
        END { for (i = 1; i <= n + 2; i++) for (j = 1; j <= count[i]; j++) print group[i, j] }
    ' "$here/symbol_order.txt" - > "$file" || [ ! -s "$file" ]; then
        return 0
    fi
    echo "build.sh: ordering $(wc -l < "$file") text symbols for $triple"
    nice -n 15 cargo rustc "$@" --bin makepad -- "${flags[@]}"
}

# sign <installed copy> <built binary> <identifier>: see the header. A failed signing restores the built copy.
sign() {
    local copy=$1 built=$2 id=$3 script=$root/tools/macos/sign-app.sh with=${MAKEPAD_SIGN_IDENTITY:-} found log
    case $triple in *-apple-darwin) ;; *) return 0 ;; esac
    [ "${HOST_SIGN:-1}" != 0 ] && [ -f "$script" ] || return 0
    if [ -z "$with" ]; then
        with="makepad local signing"
        found=$(security find-identity -v -p codesigning ${MAKEPAD_SIGN_KEYCHAIN:+"$MAKEPAD_SIGN_KEYCHAIN"} 2>/dev/null) || return 0
        case $found in *"\"$with\""*) ;; *) return 0 ;; esac
    fi
    if log=$(bash "$script" "$copy" "$id" 2>&1 < /dev/null); then
        [ "$with" != - ] || with="an ad-hoc signature"
        echo "build.sh: signed $id with $with"
    else
        echo "build.sh: signing $id failed, it stays as the linker signed it: ${log##*$'\n'}"
        cp "$built" "$copy"
    fi
}

# build <flavour> <extra rustflags> <out>
build() {
    local flavour=$1 extra=$2 out=$3
    local td=${HOST_TARGET_DIR:-$root/target/hostbuild-$flavour}
    local log=$td.log
    mkdir -p "$(dirname "$out")" "$td"
    echo "build.sh: $flavour -> $out (target dir $td, log $log)"
    local t0=$SECONDS
    local args=(--profile host --target "$triple" -p makepad-run -j "$jobs" --target-dir "$td")
    if ! (
        cd "$root" || exit 1
        export RUSTFLAGS="-Ctarget-cpu=$cpu -Z allow-features= $extra"
        nice -n 15 cargo build "${args[@]}" --bin makepad --bin makepad-launcher || exit 1
        if [ "$flavour" != gen ]; then order_text "$(cd "$td" && pwd)" "${args[@]}"; fi
    ) > "$log" 2>&1; then
        grep -E '^(warning|error)' "$log" | head -20; echo "build.sh: $flavour build FAILED (log $log)" >&2; exit 3
    fi
    echo "build.sh: $flavour built in $((SECONDS - t0)) s"
    local launcher=$(dirname "$out")/makepad-launcher
    cp "$td/$triple/host/makepad-launcher" "$launcher.new"
    sign "$launcher.new" "$td/$triple/host/makepad-launcher" nl.makepad.launcher
    mv "$launcher.new" "$launcher"
    cp "$td/$triple/host/makepad" "$out.new"
    sign "$out.new" "$td/$triple/host/makepad" nl.makepad.host
    mv "$out.new" "$out"
    if [ "$out" = "$root/target/host/makepad" ] && [ -f "$root/target/release/makepad" ] && [ "$root/target/release/makepad" -ot "$out" ]; then
        rm -f "$root/target/release/makepad" "$root/target/release/makepad.d"
    fi
}

case $mode in
plain)
    build plain "" "${HOST_OUT:-$root/target/host/makepad}"
    ;;
gen)
    dir=${2:?usage: build.sh gen <raw profile dir>}
    mkdir -p "$dir"
    build gen "-Cprofile-generate=$dir --cfg makepad_profile_runtime" "${HOST_OUT:-$root/target/host/makepad-gen}"
    ;;
use)
    prof=${2:?usage: build.sh use <merged .profdata>}
    prof=$(cd "$(dirname "$prof")" && pwd)/$(basename "$prof")
    build use "-Cprofile-use=$prof" "${HOST_OUT:-$root/target/host/makepad}"
    ;;
pgo)
    tool=$(profdata_tool)
    raw=$pgo_dir/raw
    rm -rf "$raw"
    mkdir -p "$raw"
    build gen "-Cprofile-generate=$raw --cfg makepad_profile_runtime" "$pgo_dir/makepad-gen"
    "$here/train.sh" "$pgo_dir/makepad-gen" "$raw" "$pgo_dir/train"
    "$tool" merge -o "$pgo_dir/makepad.profdata.new" "$raw"
    mv "$pgo_dir/makepad.profdata.new" "$pgo_dir/makepad.profdata"
    echo "build.sh: merged profile $pgo_dir/makepad.profdata"
    build use "-Cprofile-use=$pgo_dir/makepad.profdata" "${HOST_OUT:-$root/target/host/makepad}"
    ;;
*)
    echo "usage: build.sh plain | gen <dir> | use <profdata> | pgo" >&2; exit 2
    ;;
esac
