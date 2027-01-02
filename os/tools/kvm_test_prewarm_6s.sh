#!/usr/bin/env bash
# Boot one freshly built unified image. Run on a Linux x86_64 KVM host or
# Apple Silicon macOS with the Rust bare-metal target already available.
# --prewarm-6s also needs the Linux target and static unwinder for relax_host. It builds an
# image with prelinked slabs, whose every boot, the first one too, must link nothing on demand
# and present in time. --expect-packs (or EXPECT_SLABS=0) builds one without slabs, which boots
# from packs. A boot from the other kind of code fails either way.
set -euo pipefail

fail() { echo "kvm_test_prewarm_6s: $*" >&2; exit 1; }
code=slabs
case "${EXPECT_SLABS:-1}" in
    0) code=packs ;;
    1) ;;
    *) fail "EXPECT_SLABS is 0 or 1" ;;
esac
case "$*" in
    --kernel-smoke|--prewarm-6s) mode=$1 ;;
    "--prewarm-6s --expect-slabs") mode=$1; code=slabs ;;
    "--prewarm-6s --expect-packs") mode=$1; code=packs ;;
    *) echo "usage: $0 --kernel-smoke | --prewarm-6s [--expect-slabs | --expect-packs]" >&2; exit 2 ;;
esac
case "$(uname -s)-$(uname -m)" in
    Linux-x86_64)
        [[ -r /dev/kvm && -w /dev/kvm ]] || fail "need read/write access to /dev/kvm"
        arch=x86_64
        ;;
    Darwin-arm64) arch=aarch64 ;;
    *) fail "need Linux x86_64 KVM or Apple Silicon macOS" ;;
esac

cd "$(dirname "$0")/../.."
export CARGO_NET_OFFLINE=true
unset CARGO_BUILD_TARGET
# Either would replace the flags each image's .cargo/config.toml builds with (`--cfg makepad_os`, its CPU).
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
target=${CARGO_TARGET_DIR:-"$PWD/target"}
[[ $target == /* ]] || target="$PWD/$target"
export CARGO_TARGET_DIR="$target"
work=$(mktemp -d "${TMPDIR:-/tmp}/makepados-vm.XXXXXXXX")
log="$work/serial.log"
image="$work/makepados.mkpos.img"
finish() {
    if [[ -s $log && -n ${DEVHUB_KEEP:-} ]]; then
        mkdir -p "$DEVHUB_KEEP"
        cp "$log" "$DEVHUB_KEEP/$arch-${mode#--}.log"
    fi
    rm -rf "${work:?}"
}
trap finish EXIT

kernel_target="$arch-unknown-none"
kernel_args=(--target "$kernel_target" --bin makepados)
if [[ $arch == aarch64 ]]; then
    kernel_args+=(--features board-virt)
elif [[ $mode == --kernel-smoke ]]; then
    # This kernel tests a raw block store. The installer isolates those writes
    # on a disposable disk when the image has no resident JIT.
    kernel_args+=(--features selftest)
fi
# A host lacking the bare-metal target can use a freshly cross-built ELF.
kernel=${MAKEPAD_VM_KERNEL:-}
if [[ -z $kernel ]]; then
    (cd os/kernel && cargo build --release "${kernel_args[@]}")
    kernel="$target/$kernel_target/release/makepados"
fi
[[ -s $kernel ]] || fail "missing kernel $kernel"
package=makepad-app-makepados-installer
cargo build --release -p "$package" --no-default-features --bin "$package"
installer="$target/release/$package"
if [[ $arch == aarch64 ]]; then
    # Keep the signature on this run's private copy, outside Cargo's cache.
    cp "$installer" "$work/$package"
    installer="$work/$package"
    codesign --force --sign - --entitlements apps/makepados_installer/entitlements.plist "$installer"
fi

build=(make-image --arch "$arch" --kernel "$kernel" --app wm --out "$image")
run=(run-image "$image" --arch "$arch" --headless --timeout 30 --serial-log "$log")
if [[ $mode == --kernel-smoke ]]; then
    if [[ $arch == aarch64 ]]; then
        run+=(--cpus 2 --mem-mb 256)
    else
        run+=(--cpus 4 --mem-mb 256)
    fi
else
    cargo build --release --manifest-path os/tools/jit_prewarm/Cargo.toml --bin jit-prewarm
    export MAKEPAD_JIT_PREWARM="$target/release/jit-prewarm"
    help=$("$MAKEPAD_JIT_PREWARM" --help)
    [[ $help == *--jit-elf* && $help == *--std-bundle* ]] ||
        fail "jit-prewarm needs sealed snapshot support (--jit-elf and --std-bundle). Use --kernel-smoke until available."
    [[ $code == packs || $help == *--out-slabs* ]] || fail "jit-prewarm cannot write slabs (--out-slabs)"

    jit_target="$arch-unknown-linux-gnu"
    (
        cd os/relax_host
        if [[ $arch == aarch64 ]]; then
            host=$(rustc -vV | awk '/^host:/ {print $2}')
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C linker-flavor=ld.lld"
        fi
        cargo build --release --target "$jit_target" --bin makepad-relax
    )
    cargo build --release --manifest-path os/kvm_run/Cargo.toml --bin makepad-kvm
    "$target/release/makepad-kvm" disk pack-std --out-extent "$work/std.bundle" libs/relax/compiler/std
    "$target/release/makepad-kvm" disk pack-git --profile jit-wm-apps --repo . --out-extent "$work/git.pack"
    sources=(--jit-elf "$target/$jit_target/release/makepad-relax"
             --std-bundle "$work/std.bundle" --git-pack "$work/git.pack")
    build+=("${sources[@]}")
    if [[ $code == slabs ]]; then
        build+=(--prewarm)
    else
        # make-image --prewarm ships slabs, so this archive is made without them.
        pool_target=x86_64-linux
        [[ $arch == x86_64 ]] || pool_target=aarch64-linux-lse
        "$MAKEPAD_JIT_PREWARM" --target "$pool_target" --app wm --strict "${sources[@]}" \
            --out "$work/pool.v3" --out-codedb "$work/codedb.bundle"
        build+=(--jit-cache "$work/pool.v3" --jit-codedb "$work/codedb.bundle")
    fi
    # Either has the runner stay until the guest's verdict, not just its first frame. From packs,
    # calls may link what the startup set lacks; a compile or a failed front is a fault all the same.
    expect=--expect-zero-misses
    [[ $code == slabs ]] || expect=--expect-warm
    boot_secs=6
    run+=(--cpus 4 --mem-mb 2048 --expect-boot-secs "$boot_secs" "$expect")
fi

# A boot that linked every root from stored code of the expected kind, compiled nothing and left
# the front unloaded.
require_stored_boot() {
    local demand=0 # slabs hold every body
    [[ $code == slabs ]] || demand="[0-9]+"
    grep -aEq "relax-pool-launch v[0-9]+ hit .* missing=0 compiled=0 demand=$demand urgent=0 front=(not-needed|pending|ready) " "$1" || fail "$(basename "$1"): the boot did not launch from stored code"
    grep -aFq "PoolV2 launch ready from $code " "$1" ||
        fail "$(basename "$1"): expected a launch from $code, got: $(grep -aFm1 "PoolV2 launch ready from " "$1" || echo none)"
    if grep -aEq "the launch by slabs failed|compiling it ahead|cold boot " "$1"; then
        fail "$(basename "$1"): the boot fell back from its stored code"
    fi
}

"$installer" "${build[@]}"
"$installer" inspect-image "$image"
if [[ $mode == --prewarm-6s ]]; then
    # The first boot of a new image runs from its stored code alone.
    first="$work/first.log"
    first_run=(run-image "$image" --arch "$arch" --headless --timeout 45 --serial-log "$first" --cpus 4 --mem-mb 2048 "$expect")
    # From slabs it is held to the deadline of the timed boot below, too.
    [[ $code == packs ]] || first_run+=(--expect-boot-secs "$boot_secs")
    first_ok=1
    "$installer" "${first_run[@]}" > /dev/null || first_ok=0
    [[ -z ${DEVHUB_KEEP:-} ]] || { mkdir -p "$DEVHUB_KEEP"; cp "$first" "$DEVHUB_KEEP/$arch-first.log"; }
    [[ $first_ok == 1 ]] || fail "the first boot failed"
    require_stored_boot "$first"
fi
"$installer" "${run[@]}"
"$installer" inspect-image "$image"

require_line() {
    grep -Fq -- "$1" "$log" || fail "missing serial marker '$1'"
}
if [[ $mode == --prewarm-6s ]]; then
    # run-image above exits nonzero on any invalid record, a launch that is not as expected or a
    # missed first-present deadline. It names such a launch before a late one.
    require_stored_boot "$log"
    first_us=$(LC_ALL=C sed -nE '/relax-pool-launch v[0-9]+ hit .* first_present_us=[0-9]/{s/.* first_present_us=([0-9]+).*/\1/p;q;}' "$log")
    [[ -n $first_us ]] || fail "no first present in the launch verdict"
    (( first_us <= boot_secs * 1000000 )) || fail "first present took $first_us us, limit $boot_secs s"
    require_line "makepad-wm: linked from archive"
    require_line " fallback_mmap_from=lazy:0/0B" # the archive is mapped, never copied whole
    if grep -Fq "front requested by missing snapshot slot" "$log"; then
        fail "a missing snapshot slot triggered front restoration"
    fi
elif [[ $arch == aarch64 ]]; then
    require_line "[virtio-blk] $(( $(wc -c < "$image") / 512 )) sectors, IRQ 37"
    require_line "[virtio-net] MAC"
    require_line "[virtio-input] event queue ready, IRQ 39"
    require_line "[smp] 2 CPUs online"
    require_line "[virt] kernel boot complete, no JIT initrd"
else
    require_line "[virtio-input] up"
    require_line "[PASS] virtio_blk_store_write_ok"
    require_line "[PASS] virtio_net_arp_icmp_gateway_ok"
    require_line "[boot] epoch 0 self-tests passed"
    require_line "MAKEPADOS_SLICE0_PASS: cpus=4"
fi
echo "kvm_test_prewarm_6s: $arch $mode passed${first_us:+, launched from $code}"
