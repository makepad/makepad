#!/bin/bash
# tools/run/host/dist_macos.sh: the `makepad` JIT binary for distribution on macOS: a plain Mach-O,
# small, for any Mac of its architecture. target/host (build.sh) stays the binary a developer runs.
#   - without the test fixture crate (--no-default-features);
#   - Cargo.toml [profile.host] with the size settings below, given in cargo's environment;
#   - panic = unwind, as in every host: the compiler's recovery catches its panics;
#   - no Rust names: unexported at the link (nothing looks one up; under ThinLTO they are a third to
#     half of the file), then stripped with the local symbols (strip -x). The C
#     names stay exported, and LC_UUID stays for the binary's identity (relax-compiler os/proc.rs
#     binary_id). It is also the unstripped binary's, which names a report's host addresses: keep it;
#   - signed with the Hardened Runtime and entitlements.plist.
#
#   dist_macos.sh            build, strip, sign and check; the binaries go to DIST_OUT
#   dist_macos.sh dmg        the same, then DIST_OUT/makepad.dmg (ULMO: LZMA, opened by macOS itself)
#
# Env: DIST_OPT   opt-level (default s: z is 30% smaller and compiles half as fast, 2026-12-15)
#      DIST_LTO   fat | thin | false (default fat: 10% smaller than thin and 4% faster)
#      DIST_OUT   output dir (default <root>/target/dist)
#      DIST_SIGN  codesign identity (default -, ad hoc)
#      DIST_JOBS  cargo -j (default 4)
#      DIST_TARGET_DIR  cargo target dir (default <root>/target/distbuild-<opt>-<lto>)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
mode=${1:-build}
case $mode in build|dmg) ;; *) echo "usage: dist_macos.sh [dmg]" >&2; exit 2 ;; esac
[ "$(uname -s)" = Darwin ] || { echo "dist_macos.sh: runs on macOS" >&2; exit 2; }
triple=$(rustc -vV | sed -n 's/^host: //p')
opt=${DIST_OPT:-s}
lto=${DIST_LTO:-fat}
out=${DIST_OUT:-$root/target/dist}
td=${DIST_TARGET_DIR:-$root/target/distbuild-$opt-$lto}
mkdir -p "$out" "$td"
fail() { echo "dist_macos.sh: $*" >&2; exit 3; }
uuid() { otool -l "$1" | awk '$1 == "uuid" { print $2 }'; }

t0=$SECONDS
# RUSTFLAGS replaces .cargo/config.toml's: no -Ctarget-cpu=native. The linker drops dead code
# already (rustc passes -dead_strip). __R: Rust's v0 mangling. The remap: std's panic locations name
# rustc's own path, not this machine's toolchain folder
std_src=$(rustc --print sysroot)/lib/rustlib/src/rust
flags="-Z allow-features= -Clink-arg=-Wl,-unexported_symbol,__R* --remap-path-prefix=$std_src=/rustc/$(rustc -vV | sed -n 's/^commit-hash: //p')"
( cd "$root" && env CARGO_INCREMENTAL=0 RUSTFLAGS="$flags" CARGO_PROFILE_HOST_OPT_LEVEL="$opt" \
    CARGO_PROFILE_HOST_LTO="$lto" CARGO_PROFILE_HOST_CODEGEN_UNITS=1 CARGO_PROFILE_HOST_PANIC=unwind \
    cargo build --profile host --target "$triple" --no-default-features -p makepad-run --bin makepad --bin makepad-launcher \
    -j "${DIST_JOBS:-4}" --target-dir "$td" ) > "$td.log" 2>&1 || { tail -20 "$td.log" >&2; fail "build failed (log $td.log)"; }
echo "dist_macos.sh: opt-level $opt, lto $lto: built in $((SECONDS - t0)) s"

sign=${DIST_SIGN:--}
# (notarization asks for Apple's timestamp; an ad-hoc signature takes none)
stamp=--timestamp; [ "$sign" = - ] && stamp=--timestamp=none
for bin in makepad makepad-launcher; do
    built=$td/$triple/host/$bin
    cp "$built" "$out/$bin.new"
    # (its warning: the linker's ad-hoc signature goes; codesign replaces it)
    strip -x "$out/$bin.new" 2> /dev/null
    id=$(uuid "$out/$bin.new")
    [ -n "$id" ] && [ "$id" = "$(uuid "$built")" ] || fail "$bin lost its LC_UUID"
    entitlements=()
    [ "$bin" = makepad ] && entitlements=(--entitlements "$here/entitlements.plist")
    codesign --force --options runtime "$stamp" "${entitlements[@]}" --sign "$sign" "$out/$bin.new" 2> "$td.sign.log" || { cat "$td.sign.log" >&2; fail "signing $bin"; }
    codesign --verify --strict "$out/$bin.new" || fail "$bin's signature"
    mv "$out/$bin.new" "$out/$bin"
    echo "dist_macos.sh: $out/$bin: $(stat -f %z "$built") bytes built, $(stat -f %z "$out/$bin") stripped and signed, uuid $id"
done
echo "dist_macos.sh: unstripped: $td/$triple/host/makepad"
if LC_ALL=C grep -aq relax_provided_fixture "$out/makepad"; then fail "the test fixture is in the binary"; fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/makepad-dist.XXXXXX")
trap 'rm -rf "${tmp:?}"' EXIT
# a signature that verifies can still forbid JIT code (entitlements.plist): run some
mkdir -p "$tmp/app/src" "$tmp/home" "$tmp/image"
printf '[package]\nname = "dist-smoke"\nversion = "0.1.0"\nedition = "2021"\n[workspace]\n' > "$tmp/app/Cargo.toml"
echo 'fn main() { println!("caught {}", std::panic::catch_unwind(|| panic!("expected")).is_err()); }' > "$tmp/app/src/main.rs"
( cd "$tmp/app" && env RELAX_HOME="$tmp/home" RELAX_CACHE_DIR="$tmp/home/cache" RELAX_TARGET_DIR="$tmp/home/target" RELAX_STD="$root/libs/relax/compiler/std" \
    "$out/makepad" run --quiet --unattended dist-smoke ) > "$tmp/log" 2>&1 || { rc=$?; cat "$tmp/log" >&2; fail "the signed makepad does not run a program (exit $rc)"; }
grep -qx "caught true" "$tmp/log" || { cat "$tmp/log" >&2; fail "the signed makepad ran a program wrong"; }
echo "dist_macos.sh: the signed makepad runs a program"

if [ "$mode" = dmg ]; then
    cp "$out/makepad" "$out/makepad-launcher" "$tmp/image/"
    # (HFS+: hdiutil's guess of an APFS volume's size can be too small for the files, and one given
    # with room to spare makes a 1-2 MB larger image)
    hdiutil create -ov -fs HFS+ -volname Makepad -srcfolder "$tmp/image" -format ULMO "$out/makepad.dmg" > "$td.dmg.log" 2>&1 || { cat "$td.dmg.log" >&2; fail "hdiutil"; }
    echo "dist_macos.sh: $out/makepad.dmg: $(stat -f %z "$out/makepad.dmg") bytes"
fi
