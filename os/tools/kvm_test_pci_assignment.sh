#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Nested SVM or VMX required. No Linux image, host PCI access or network.
set -euo pipefail
cd "$(dirname "$0")/../.."
test -r /dev/kvm -a -w /dev/kvm || { echo "KVM access required" >&2; exit 2; }
export CARGO_NET_OFFLINE=true
(
    cd os/kernel
    unset RUSTFLAGS
    cargo --config 'target.x86_64-unknown-none.rustflags=["-Dwarnings"]' build --offline \
        --target x86_64-unknown-none --release --features selftest --target-dir target
)
(
    cd os/kvm_run
    RUSTFLAGS="-D warnings" cargo build --offline --bin makepad-kvm --release --target-dir target
)
log="$(mktemp)"
trap 'rm -f -- "$log"' EXIT
os/kvm_run/target/release/makepad-kvm \
    --kernel os/kernel/target/x86_64-unknown-none/release/makepados \
    --cpus 4 --mem-mb 512 --mock-pci-gpu --timeout 60 2>&1 | tr -d '\r' | tee "$log"
for value in 0x11223344 0x55667788; do
    grep -Fxq "[hv] exclusive PCI guest $value passed DMA, denial, MSI-X, reset and reclaim" "$log"
done
grep -Fq '[PASS] hv_pci_assignment' "$log"
grep -Fxq '[makepad-kvm] mock-pci-gpu: flr=4 irq=2 denied=2 dma=2 drains=4 illegal_irq=0 illegal_dma=0 faults=0' "$log"
echo 'KVM_PCI_ASSIGNMENT_PASS'
