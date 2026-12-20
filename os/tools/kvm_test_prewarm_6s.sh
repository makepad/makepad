#!/usr/bin/env bash
# Boot one freshly built unified image. Run on a Linux x86_64 KVM host or
# Apple Silicon macOS with the Rust bare-metal target already available.
# --prewarm-6s also needs the Linux target and static unwinder for jit_host.
set -euo pipefail

fail() { echo "kvm_test_prewarm_6s: $*" >&2; exit 1; }
case "$*" in
    --kernel-smoke|--prewarm-6s) mode=$1 ;;
    *) echo "usage: $0 --kernel-smoke | --prewarm-6s" >&2; exit 2 ;;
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

    jit_target="$arch-unknown-linux-gnu"
    (
        cd os/jit_host
        if [[ $arch == aarch64 ]]; then
            host=$(rustc -vV | awk '/^host:/ {print $2}')
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C linker-flavor=ld.lld"
        fi
        cargo build --release --target "$jit_target" --bin makepad-jit
    )
    cargo build --release --manifest-path os/kvm_run/Cargo.toml --bin makepad-kvm
    "$target/release/makepad-kvm" disk pack-std --out-extent "$work/std.bundle" libs/relax/compiler/std
    "$target/release/makepad-kvm" disk pack-git --profile jit-wm-apps --repo . --out-extent "$work/git.pack"
    build+=(--prewarm --jit-elf "$target/$jit_target/release/makepad-jit"
            --std-bundle "$work/std.bundle" --git-pack "$work/git.pack")
    run+=(--cpus 4 --mem-mb 2048 --expect-boot-secs 6 --expect-zero-misses)
fi

"$installer" "${build[@]}"
"$installer" inspect-image "$image"
"$installer" "${run[@]}"
"$installer" inspect-image "$image"

require_line() {
    grep -Fq -- "$1" "$log" || fail "missing serial marker '$1'"
}
if [[ $mode == --prewarm-6s ]]; then
    # run-image above exits nonzero on any invalid record, non-strict launch
    # or missed first-present deadline. Keep the wire grammar in VmSession.
    # Only legacy guests need separate WM and hydration confirmations.
    if ! grep -Fq -- "relax-pool-launch" "$log"; then
        require_line "[jit-boot] warm code-snap ready"
        require_line "[jit-boot] makepad-wm first frame"
        require_line "[jit-boot] makepad-wm: background hydration complete"
    fi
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
echo "kvm_test_prewarm_6s: $arch $mode passed"
