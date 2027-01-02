#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# A private Linux root for the DevHub worker proof. No distribution or registry.
set -euo pipefail
if [ "$#" -ne 1 ] || [ ! -s "$1" ]; then
    echo "usage: $0 <local x86_64 Linux vmlinux (stripped) or bzImage>" >&2
    exit 2
fi
kernel="$(cd -- "$(dirname -- "$1")" && pwd -P)/$(basename -- "$1")"
cd "$(dirname -- "$0")/../../.."
tmp="$(mktemp -d)"
trap 'rm -rf -- "${tmp:?}"' EXIT
export CARGO_NET_OFFLINE=true
export RUSTFLAGS="-D warnings"
target=x86_64-unknown-linux-gnu
agent="${CARGO_TARGET_DIR:-target}/$target/release/agent-init"
mkdir -p "$tmp/root/bin"
RUSTFLAGS="-D warnings -C target-feature=+crt-static" cargo build --offline --release \
    --bin agent-init -p makepad-agent-vm-init --target "$target"
rustc --edition 2021 --target "$target" -C target-feature=+crt-static -D warnings -O \
    os/tools/kvm_devhub/guest/probe.rs -o "$tmp/root/bin/probe"
for tool in vm_img kvm_devhub; do
    cargo build --offline --release --manifest-path "os/tools/$tool/Cargo.toml" --target "$target" --target-dir "os/tools/$tool/target"
done
packer="os/tools/vm_img/target/$target/release/vm-img"
"$packer" build --arch x86_64 --kernel "$kernel" --rootfs "$tmp/root" --init "$agent" --target-mib 16 --out "$tmp/guest"
"$packer" verify --dir "$tmp/guest"
"os/tools/kvm_devhub/target/$target/release/makepad-os-kvm-devhub" --vm-dir "$tmp/guest"
