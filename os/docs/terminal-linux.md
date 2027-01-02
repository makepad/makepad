# Linux in MakepadOS Terminal

Opening Terminal creates one ephemeral Linux machine on the session's reader
thread. SoftVM is the default. The native JIT host runs the existing
[ARM64 interpreter](../arm64_softvm/) and exchanges PL011 serial bytes with
the terminal emulator. Closing the session releases its RAM. Each session
has one CPU, 192 MiB of guest RAM and a root filesystem in memory.

The host passes no shell command, working directory, environment, disk,
workspace, clipboard device or network interface to this guest. The usual
terminal escape sequences still reach the emulator. Use trusted local
images. The current Apple kernel seeds the VM from a timer-based generator.
Keep secrets and cryptographic key generation out of this guest.

## Prepare a private image

Use a locally supplied, uncompressed ARM64 Linux Image with PL011 console,
initramfs, devtmpfs, procfs and sysfs support. Supply a static ARM64 BusyBox
including sh, mount, setsid, cttyhack and uname. The host image tools package
these files offline. Keep the kernel and filesystem outside source control.

```sh
dho900-img terminal-initramfs "$BUSYBOX_ARM64" "$PRIVATE/initramfs-arm64.cpio"
apple-img patch-store --store "$STORE" \
    --put "/vm/Image-arm64=$IMAGE_ARM64" \
    --put "/vm/initramfs-arm64.cpio=$PRIVATE/initramfs-arm64.cpio" \
    --put-str /etc/terminal-vm=softvm
```

The same keys can be supplied to `dho900-img store` with `--put`. Omitting
`/etc/terminal-vm` selects SoftVM. On Apple hardware follow the
[USB-C recovery guide](hw/apple/usb-c-and-el2.md) before replacing any store.
A replacement store must include the guest files again.

At the prompt, `uname -m` should return `aarch64` and `echo $((6*7))`
should print `42`. The console uses a serial port. After resizing a window,
use `stty rows 40 cols 100` with the dimensions needed by full-screen tools.

## Opt in to hardware virtualization

The experimental `realvm` setting uses the kernel's VM creation and guest
RAM mapping operations through the [x86 VMM](../vmm/). It places more trust
in the hardware virtualization backend. Set it only on a machine with an
enabled VMX or SVM backend and a stripped Linux `vmlinux` with serial console
and initramfs support. Use a static x86-64 BusyBox.

```sh
dho900-img terminal-initramfs "$BUSYBOX_X86_64" "$PRIVATE/initramfs-x86_64.cpio"
apple-img patch-store --store "$STORE" \
    --put "/vm/vmlinux-x86_64=$VMLINUX_X86_64" \
    --put "/vm/initramfs-x86_64.cpio=$PRIVATE/initramfs-x86_64.cpio" \
    --put-str /etc/terminal-vm=realvm
```

The console tries `/vm/vmlinux-x86_64` first, then `/vm/bzImage-x86_64`, and
finally `/vm/vmlinux` (advancing only on `NotFound`), accepting either plain
images or `MKPLZ401`-packed raw kernels. Keeping the console kernel at
`/vm/vmlinux-x86_64` avoids colliding with DevHub VM OTA's `/vm/vmlinux`, which
does not require `CONFIG_BLK_DEV_INITRD=y`.

An unavailable backend, missing image or unknown mode produces a console
error. There is no automatic switch between modes. The M4 desktop enters
EL1 and currently has no PAL backend for running hardware guests. The
separate EL2 tracer cannot supply one. Keep `softvm` selected there.

See [isolated workloads](isolated-workloads.md) for the proposed ARM64 hardware boundary and Linux ABI.
