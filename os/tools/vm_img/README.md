# Offline Linux build guests

`vm-img` packs a local Linux sysroot, a matching kernel and the Makepad guest
agent into a reproducible bundle for the MakepadOS build VM. It runs without
root, network access, mount privileges, a loop device or external filesystem
tools. Its Cargo workspace uses only path dependencies within this checkout.

## Provisioning inputs

The operator supplies all guest software from approved local sources. The
repository does not supply or download Linux, a distribution root filesystem,
toolchain packages or a Cargo registry. Record the input versions, hashes,
permissions, target architecture and Makepad revision with the provision.
Keep the input directories immutable throughout the build.

- On x86-64, use an uncompressed little-endian ELF64 `vmlinux` with executable
  load segments in low RAM. Strip it first (`llvm-strip`): the packer stores
  the whole file. It also still takes a Linux `bzImage` with boot protocol 2.12 or
  newer, `LOADED_HIGH` and `XLF_KERNEL_64`. The VMM enters the protected-mode
  payload at offset `0x200`. It rounds the preferred load address up to a
  2 MiB boundary with a 16 MiB minimum and reserves the larger of the
  payload and the decompressor's `init_size`. Any initrd must fit above
  that region and at or below the inclusive `initrd_addr_max`.
- On AArch64, use an uncompressed little-endian Linux `Image` with a modern
  header and nonzero `image_size`. Allow guest RAM for BSS, boot structures
  and any initrd on both architectures.
- Provide a guest root directory with a real shell, Rust compiler and Cargo,
  linker and build utilities, system headers, libraries and any other build
  inputs expected by the workload. Executables must be on the guest PATH
  (`/usr/local/bin`, `/usr/bin`, `/bin`, `/usr/sbin`, `/sbin`). Include all
  dependencies for offline resolution. Avoid per-user toolchain shims.
  The host supplies read-only shell commands in /lease/bin for makepad,
  cargo-makepad and makepad-remote. They use the manifest at /src/Cargo.toml
  even from subdirectories and require a POSIX shell at /bin/sh.
- Supply `agent-init` from `makepad-agent-vm-init` compiled for that Linux
  architecture. Prefer a static binary. A dynamic binary requires its ELF
  interpreter and shared libraries inside the guest. The packer installs
  it at `/init` and makes `/sbin/init` a link to it, including on merged
  `/usr` systems. Existing init files in the input tree remain untouched.
- Optional `--cargo-cache DIR` copies the **contents** of a sanitized Cargo
  home into the writable disk at `/cargo-home`. Provide local `registry` and
  `git` data, or vendored sources and matching `config.toml` with paths valid
  inside the guest. Exclude credentials, host-specific paths and build state.
- Optional `--initrd FILE` copies a nonempty local ramdisk verbatim. Omit
  this for direct root boot. An initramfs supplying its own `/init` must
  switch to the real root and run its agent.

Build the boot-critical Linux drivers into the kernel when booting directly.
Enable virtio MMIO and block, ext2 or ext4 with ext2 support, ELF binaries,
procfs, sysfs, tmpfs, devtmpfs, Unix PTYs, FUSE and virtio-fs, virtio-vsock
and console support. Enable shell scripts (`CONFIG_BINFMT_SCRIPT=y`), OverlayFS and tmpfs extended attributes
(`CONFIG_OVERLAY_FS=y` and `CONFIG_TMPFS_XATTR=y`). Enable SMP for multiple vCPUs. Enable `CONFIG_VIRTIO_BALLOON=y` and
`CONFIG_PAGE_REPORTING=y` so a running guest returns free RAM to the host. On x86 enable
`CONFIG_VIRTIO_MMIO_CMDLINE_DEVICES`, ACPI, APIC and the 8250 console.
AArch64 uses the generated device tree, interrupt controller, architectural
timer and PSCI. Include initrd and matching decompressor support if used.
For Venus, build PCI, virtio PCI, DRM and the virtio GPU driver into the
kernel. On ARM include the generic PCI host controller and ECAM. Apple
Stage-2 maps 16 KiB leaves. Use a 16 KiB guest page size or a driver
that negotiates the virtio GPU blob alignment and honors 16 KiB sizes
and offsets. Partial leaves are rejected. The root
needs the Vulkan loader, the Venus ICD manifest and its matching Mesa
libraries (see [Graphics and sound](#graphics-and-sound)). Use the current agent-init with the GPU probe messages. PID 1
has no module loader or device manager. A CPU template boots with an empty
PCI root. A GPU clone gets its own device, re-enumerates PCI through
`/sys/bus/pci/rescan` and opens the corresponding `/dev/dri/renderD*`
character device before mounting either workspace.

The worker probes one disposable clone before announcing Venus. A failure
leaves CPU leases available. For `GPU template unavailable` inspect the
guest console, the PCI host in its device tree or ACPI tables, virtio device
ID `0x0010` in sysfs, and devtmpfs on `/dev`. Rebuild the guest from the
approved inputs after correcting a missing driver or an older agent.
Before checking DRM, the worker creates a real Venus context and a
host-visible blob on the disposable clone. It requires the GPU channel
and its entire pin budget to be released. A context or pin probe error
identifies this earlier step. Verify the ICD and supported Vulkan subset
separately with a GPU lease that dispatches against storage buffers and
reads a rendered color target. Check that CPU-only clones have no GPU and
that two consecutive GPU leases see fresh bindings. Native depth attachment
support, timeline semaphores and physical buffer addresses are outside this
Venus profile.

### x86 guest GPU checks

The host needs SVM with nested paging or VMX with EPT and an active
GB202 backend with private guest channels. The host desktop and each
guest use distinct page directories. An unsupported adapter, software
framebuffer or unavailable shared-frame capability leaves the VM pool
CPU-only. Enable ACPI PCI enumeration and MMCONFIG in the guest. Keep
the preassigned high 64-bit PCI aperture clear. Each guest uses 4 KiB
frames and re-enumerates the empty root bus after restore.

On a DevHub KVM worker, run `os/tools/kvm_test_baremetal_all.sh` with
offline Cargo. Check for `[hv] shared BAR revoke and remap verified on both vCPUs`
in the serial output. A skipped hypervisor test means that the outer
hypervisor did not expose a supported backend. The platform boot checks
alone cannot confirm nested invalidation. On an approved physical host,
keep a native window active. Run two guest contexts concurrently, dispatch
a storage-buffer shader, read back its result and draw indexed geometry
with a negative-height viewport. Verify separate CE and GR channels and a
distinct page directory per context. Release one context while the other
still renders. Check channel disable, object release, page directory detach
and invalidation before reuse. Repeat the lease and check for stale writes
or loss of host drawing. An unclassified fault or uncertain teardown
disables admission. Preserve the console and driver diagnostics for review.

### Exclusive x86 PCI leases

`vm-gpu=exclusive` needs a spare function with a separate DMA and interrupt
remapper. Each lease boots a fresh VM with private RAM. The guest sees one
GPU at `0000:00:01.0`. Supply a compatible built-in DRM driver, any authorized
firmware it needs, MSI-X support and matching userspace libraries. PID 1
checks the requested vendor, device, display class and the render node's
device number and opens that node before accepting either mount. A failed
probe ends the lease. A Venus clone cannot satisfy this request.

The current qualified device is the monitor's synthetic PCI function.
Run `os/tools/kvm_test_pci_assignment.sh` on a nested SVM or VMX DevHub
worker. Require both guest verifications and `KVM_PCI_ASSIGNMENT_PASS`.
Each guest writes through its own VT-d mapping, attempts an unmapped DMA,
receives an interrupt and traps both protected MSI-X pages. The monitor
checks four resets, two accepted writes, two denials and two interrupts.
This exercises the kernel and monitor independently of the Linux driver.

Physical profiles stay unavailable. Before adding a board to
`pci::assignment::qualified_handoff`, record its exact function, subsystem
and revision, upstream port and all peers, firmware MMIO reservations,
ACS settings, remapper scopes and initial state. For AMD-Vi also verify
the IVHD entry format, unit revision and exclusion controls. Document
which BAR pages the guest may program, where MSI-X resides, which reset
covers the entire function and how to verify erasure of VRAM, firmware
state and other device-local storage. PCI configuration readback alone
cannot establish that erasure. See the [hardware facts and unresolved
requirements](../../../docs/hw-specs/x86-pci-assignment.md).

For an approved profile the hardware manager should confirm the display
owner remains on the host. Check that the first guest gets its own render
node, then stop it, verify both remapping fences, reset and state erasure,
and repeat with independent input. A failed activation or handback retains
the adapter and any potentially reachable pages. Preserve the kernel
`[iommu]` and `[hv]` messages, the guest console and the controller status
for review. Do not retry or repurpose a quarantined adapter.

### Graphics and sound

Take every Mesa package from one build: the driver, the implicit layers and
the Venus ICD (`libvulkan_virtio.so`) share private interfaces. The ICD of
an x86-64 guest must match the Mesa of its root, not the newest release.
Programs open these libraries at run time, so a closure over ELF `NEEDED`
entries misses them. Name them in the package list:

- Vulkan and GL: the Vulkan loader, headers and tools, the Venus ICD, Mesa,
  libglvnd (`libEGL.so.1`, `libGLESv2.so.2`), GBM and libdrm.
- Windowing: the Wayland client, cursor and EGL libraries, libX11, libXext,
  libXi, libXrandr, libXfixes, libXcursor, libxkbcommon and the xkb data.
- Sound: alsa-lib with its `/usr/share/alsa` configuration, alsa-utils and
  the PulseAudio client library. No sound server runs in the guest.
- Fonts: fontconfig, FreeType and at least one font family. Write
  `/etc/fonts/fonts.conf` with its cache directory under `/tmp`, since the
  root is read-only.

Keep the headers, the `.so` links and the pkg-config files for crates that
link these libraries, and a C compiler as `/usr/bin/cc`. Close the pkg-config
files over `Requires` and `Requires.private` as well: `wayland-client` cannot
be resolved without `libffi.pc`, nor `x11` without `xau.pc`. Check every
package with `pkg-config --cflags --libs`; `--modversion` does not follow
requirements.

Headless guests have no sound device. Build `CONFIG_SND_DUMMY=y` and
`CONFIG_SND_ALOOP=y` with ALSA PCM, the high-resolution timer and the
sequencer into the kernel. ALSA's default device then plays and records in
real time, and the loopback card returns what was played. devtmpfs creates
`/dev/snd`. No `asound.conf` is needed.

Mesa's Venus driver reports a memory allocation as done before the renderer
has answered. Set `VN_PERF=no_async_mem_alloc` for a program which must see
`VK_ERROR_OUT_OF_DEVICE_MEMORY` from `vkAllocateMemory` itself.

Size the target for what a job leaves on it, not for the sources. The script
engine's debug test build has dozens of test programs: without debug info
(`CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0`) it takes about
1.1 GiB, with debug info it overflows 2048 MiB, and the linker then dies with
a bus error. A larger target costs that much host RAM for every clone. On a
16 GB host a 4096 MiB target leaves no room for one.

## Reproducible build and verification

Run on an authorized DevHub worker from the checkout root with the required
Rust target and linker already available. These examples assume pre-existing
`inputs/x86_64` and `inputs/aarch64` directories. Each output directory must
be new, outside the input trees, with its parent already present.

```sh
export CARGO_NET_OFFLINE=true
export RUSTFLAGS="-D warnings"
cargo test --offline --manifest-path os/tools/vm_img/Cargo.toml
cargo build --offline --release --manifest-path os/tools/vm_img/Cargo.toml
tool=os/tools/vm_img/target/release/vm-img

cargo build --offline --release -p makepad-agent-vm-init --bin agent-init --target x86_64-unknown-linux-musl
"$tool" build --arch x86_64 --kernel inputs/x86_64/vmlinux \
  --rootfs inputs/x86_64/rootfs --init target/x86_64-unknown-linux-musl/release/agent-init \
  --cargo-cache inputs/x86_64/cargo-home --target-mib 1024 --out guest-x86
"$tool" verify --dir guest-x86

cargo build --offline --release -p makepad-agent-vm-init --bin agent-init --target aarch64-unknown-linux-musl
"$tool" build --arch aarch64 --kernel inputs/aarch64/Image \
  --rootfs inputs/aarch64/rootfs --init target/aarch64-unknown-linux-musl/release/agent-init \
  --out guest-arm
"$tool" verify --dir guest-arm
```

The packer stores a raw `vmlinux` or `Image` in an `MKPLZ401` container, under
the same name: plain LZ4 in independent 256 KiB blocks, with a checksum per
block and a SHA-256 of the whole kernel. The host restores and checks it before
it loads the guest, so the guest has no decompressor. A damaged container is
refused, never read as a plain kernel. `SHA256SUMS` names the stored bytes.

**Update the resident before staging a packed bundle.** A resident without the
reader cannot boot one. Current residents and tools still take a bundle with a
plain `vmlinux`, `Image-arm64` or `bzImage`. For an x86-64 `bzImage`, substitute
`--kernel inputs/x86_64/bzImage` in the first build command. It has its own
compression and is copied verbatim to `vmlinux`.

Build and verify check the restored kernel's header and layout up to the
x86 PCI hole at `0xb0000000`. The VMM checks the configured RAM and full
device command line at boot. Offline verification does not execute the kernel.

Use a case-sensitive Unix filesystem for the inputs to preserve executable
modes, links and distinct Linux filenames. Input entry names and link targets
must be UTF-8. The packer preserves Unix permission and sticky bits, clears
set-ID bits, assigns UID and GID zero, sets timestamps to zero and sorts guest
paths. It preserves symlinks as guest links without following them on the
host. It rejects lexical traversal above the volume, special files and
non-directory mount points. Supply an unpacked sysroot with empty mount
directories. Hard-linked files are copied separately. Extended attributes,
file capabilities and ACLs are omitted.

| Artifact | Guest use |
| --- | --- |
| `MKPVMRT1` | Raw ext2 root volume exposed read-only as `/dev/vda` |
| `MKPVMTG1` | Raw ext2 writable seed exposed as `/dev/vdb` at `/target` |
| `vmlinux` | x86-64 kernel under `/vm`: a packed ELF, or a plain ELF or bzImage |
| `Image-arm64` | AArch64 kernel under `/vm`: a packed or plain Image |
| `initrd` | Optional ramdisk under `/vm` |
| `SHA256SUMS` | Sorted SHA-256 digest and basename for each artifact |

Both disk IDs identify store extents. Byte zero starts the raw Linux volume.
The packer uses 4 KiB blocks, deterministic filesystem IDs and sparse block
maps. `--target-mib` reserves at least that much **free** space after metadata
and cache data, defaulting to 1024 MiB. Size it for build output. Sparse
host files save local allocation, but hashing and staging process the entire
logical byte range. Allow for that size in the Store and boot medium.
Each concurrent VM reserves physical RAM for a private copy of **every**
target block, including seeded cache contents and the copy-on-write index.
It allocates data pages only as blocks change. The resident reports the
guest RAM, target length and private disk reservation in its boot log.
If no slot fits, use a smaller target or a host with more free RAM.

The guest command line includes `root=/dev/vda ro rootwait makepad.devhub=1 init=/init`.
PID 1 prepares `/proc`, `/sys`, `/dev`, `/dev/pts`, `/tmp` and `/run`.
After seeding it mounts the private target disk and the read-only virtio-fs
workspace at `/run/devhub/base`. A tmpfs upper at `/run/devhub/upper` presents
a writable `/src` so Cargo can create a lockfile. Source edits disappear at
teardown. PID 1 checks both backing mounts before opening the writable
virtio-fs share at `/lease`. Rebuild the guest agent together with the resident
when the mount list changes. A mismatch fails before launching the job.
Builds use `HOME=/tmp`, `CARGO_HOME=/target/cargo-home`,
`CARGO_TARGET_DIR=/target/build` and `TMPDIR=/target/tmp`. PID 1 makes that
folder on the private target disk and names it in `TMPDIR`, `TMP` and `TEMP`
itself. The host sets none of the three, so an older image keeps its own.
`/lease/tmp` is on the scratch share, where the host can read it. Cargo can
clean its build directory without unmounting the target or deleting the
offline cache.
A direct `makepad` lease command builds the CLI from the pinned workspace.
The scratch share keeps guest permissions, timestamp changes, symlinks
and Unix socket names for that lease. Linux resolves symlink targets in
the guest. The host creates no corresponding links or sockets.
The existing `--keep` file transport preserves regular file paths and
bytes only.

For a VM job, `--input NAME=archive` accepts raw tar or gzip-compressed
tar with relative paths. The worker verifies the length and SHA-256 before
making `/lease/archives/<hash>` readable in that lease. The guest agent
extracts the archive before executing the command and sets `NAME` to the
private directory. A seeded app home gets a separate writable copy. Both
directories live under `/tmp/devhub` until the VM exits. Use raw tar for
large inputs to stream the contents directly to disk. A compressed tar
also needs space in guest memory for its compressed and expanded bytes.
Build the agent and host together before using this feature. The root
filesystem needs neither a shell nor an external archive utility for it.

Verification checks the exact file set and hashes, boot format and architecture,
then reads both volumes through Makepad's ext filesystem driver. It checks disk
roles, size, mount paths, the agent and its ELF interpreter, and writable
target capacity. Rebuild into a second directory and compare `SHA256SUMS` to
check reproducibility. The manifest detects changes but provides no signature.
A real boot is still needed to check kernel configuration, runtime libraries
and toolchain completeness. Unit tests use synthetic, nonbootable binaries.

## Manager staging

For x86, use `makepad-kvm disk put-vm <store-image> guest-x86` on a prepared
local Store with adequate space. For a full one-shot production WM bundle,
use clean committed root and `apps/apps` checkouts, an existing fleet identity
and a [client or worker configuration](../../docs/devhub-workers.md).

```sh
os/tools/boot_node_makepados.sh --dry-run --out-dir "$bundle" \
  --devhub-conf "$config" --fleet-dir "$fleet" --vm-dir guest-x86 \
  --max-bundle-mb "$esp_headroom_mib"
```

Use a fresh private output directory. The Store contains the supplied fleet
identity. Choose the limit from actual ESP headroom including the Store and
boot files. The script stages the production WM and its DevHub panel in the
root pack and the shell in a separate `apps-msh` pack. Without
`--devhub-conf` the default Desklink demo starts a different entry point.
Omit `--vm-dir` for a resident-only image. When producing or checking a
prewarmed pool, supply the matching nested extent via `--apps-pack` to
`jit-prewarm` and `apple-img net put-pool`.
The script prints the separate operator actions. The FAT32 boot path needs
the entire store in one file under 4 GiB. If the machine already selects an
NVMe Store, it takes precedence over the bundle's RAM Store. Confirm the
selected Store and its VM extent IDs in the boot log. Staging this bundle
does not modify an existing device Store.

For ARM64, the hardware manager can stage the verified directory with
`apple-img net put-vm <target> guest-arm --ota-key-file <key-file>`.
A running x86-64 image with an OTA key takes its guest the same way, with
`--arch x86_64`: its Store has no ESP size limit. A guest of the other
architecture is refused before anything is sent.
Reserve space for all staged parts and a contiguous extent for each new disk
until activation. The upload only stages the guest. Activation and reboot
remain separate operator actions.
