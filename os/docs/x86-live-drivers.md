# Live USB development on x86-64

The driver image boots a production kernel and a development resident. The
kernel owns the Ethernet adapter, patch queue, watchdog and reset path. The
resident compiles the selected probe and runs it against a snapshot of the
USB inventory. A separate input worker can read an attached wheel without
starting the window manager.

## Provision a private image

Use the existing x86-64 Linux, UEFI and bare-metal Rust targets. Keep the
per-device key, paired store, EFI directory and generated disk image private.
The store contains the raw key. Anyone who can read the image can authorize
maintenance, including a kernel replacement.

```sh
umask 077
trial=$(mktemp -d)
dd if=/dev/urandom of="$trial/key" bs=32 count=1
printf 'ip=192.0.2.10/24 gw=192.0.2.1\n' >"$trial/network"
bash os/tools/build_baremetal_esp.sh "$trial/dev.img" --subdir \
    --driver-probe --key-file "$trial/key" --net "$trial/network" --watchdog-secs 180
```

Replace the example addresses with a reserved wired address and its gateway.
For a directory bundle use `os/tools/boot_node_makepados.sh --driver-probe`
with the same key, network settings and watchdog. Both builders stage files.
Neither writes the host partition table or switches the host boot target.

The kernel selects a VirtIO store first, then the unique GPT MakepadOS store
on NVMe, then the loader's RAM image when neither disk is selected. An empty
or corrupt selected partition can prevent the paired RAM store from being
used. Provision a store image with the actual partition's capacity. Use
`makepad-kvm disk create`, `disk format`, `disk pack-std` and the same
`seed_x86_store` helper as the EFI builder. Keep the private key and probe
consistent across both images. Use the store type from
`os/core/src/gpt.rs`. Never format the parent disk.

For a disposable trial, build the x86 kernel with `--features loader-store`
and supply a paired `store.img.lz4` on the EFI volume. The kernel uses only
the RAM store, disables persistent boot-slot writes and leaves live edits in
RAM until reset. A missing or unreadable RAM store leaves the kernel without
a store. In KVM, supply the uncompressed image with `--ram-store`.

The probe builder writes the six bytes `kernel` to `/boot/display`. This
keeps the boot console visible while the resident reports USB devices and
network status. Omit that key in a graphical image so the application can
take ownership of the framebuffer.

## Try one boot

Keep the existing boot order and use a separate EFI directory and a one-time
firmware BootNext entry. An optional GRUB menu entry can chainload the same
`/EFI/makepados/BOOTX64.EFI` on the EFI system partition. A reset returns to
the default boot order once the firmware has consumed BootNext.

After PCI discovery, the kernel starts its software timer and attempts to
arm the AMD hardware watchdog with 15 seconds of extra time. Look for
`hw=sp5100_tco` or `sw-tsc` in the boot log. A software timer requires a
running interrupt handler. A hang in firmware, early startup or before the
watchdog arms can still require a physical reset. A successful maintenance
request extends the interval. Stop sending requests to allow the timer to
expire.

## Inspect and patch

Use the host build of `makepad-kvm` on the trusted development network.

```sh
target=192.0.2.10:9000
makepad-kvm ota --to "$target" --key-file "$trial/key" ping
makepad-kvm ota --to "$target" --key-file "$trial/key" console
makepad-kvm ota --to "$target" --key-file "$trial/key" --timeout-ms 5000 \
    patch /drivers/usb_probe/src/lib.rs os/drivers/usb/usb_probe/src/lib.rs
makepad-kvm ota --to "$target" --key-file "$trial/key" read-pstore
makepad-kvm ota --to "$target" --key-file "$trial/key" reboot
```

The `/sys/live_drivers` marker selects one removable probe. Edit the
probe's revision byte to distinguish replacements. On each invocation the
probe receives a word with VID in bits 0–15, PID in 16–31, class in 32–39,
speed in 40–47 and interface count in 48–55. An empty inventory supplies
zero. The high byte is available for the revision. The probe has no device
handle or USB output capability. The resident refuses patches to manifests,
the shared API and other paths. It attempts to restore the prior source on
a failed replacement. Only successful code is saved to the selected store.
RAM store edits disappear on a cold reboot.

The separate wheel input worker reports its first sample and pedal axis
midpoint crossings. See the [CSL DD evidence and open measurements](hw/usb/fanatec-csl-dd.md).
The game input API receives the three axes in Y, Z, Rz order, matching
the Apple backend. Calibrate pedal assignments in the game by pressing
throttle, brake and clutch separately.
Keep physical actuation disabled until the device protocol is established.

## Exercise recovery in KVM

On an x86-64 Linux builder with KVM, supply the host tool, production
kernel and an optional resident built with the `selftest` feature.

```sh
python3 -I os/tools/kvm_test_maintenance.py "$tool" "$kernel" "$resident"
```

The test uses temporary stores and keys. The first pair of boots runs
without serial or VirtIO devices. It checks refusal of unauthorized requests,
watchdog expiry, remote console, kernel replacement and reset. With a resident
the test also changes the USB probe revision, reads back its return value,
rejects invalid source and a wrong entry signature, and checks that a warm
boot still runs the accepted revision. Each revision has its own source path
because the JIT keeps source snapshots for the life of a compilation unit.

## Maintenance protocol

The host requests a nonce with `MKPQ`. The responder returns the prefix
and 32 nonce bytes. Both sides derive a request key with HMAC-SHA256 over
that response using the 32-byte device key. The existing maintenance HMAC
authenticates the header and payload digest with the request key. The
responder checks stream admission before reserving pages, verifies the
reassembled payload and consumes the nonce before executing the command.
Use one maintenance client at a time. A second client can consume the
challenge while the first is preparing a request.

Bare-metal commands fail closed without a provisioned key. An unpaired
local KVM test guest retains the loopback runner's legacy protocol.
Authentication covers command integrity. The UDP packets, logs and
acknowledgements are visible on the wire. Use an isolated trusted link.
Hot replacement of safe Rust does not provide a hardware isolation
boundary. Keep a known working boot image and a physical reset path.
