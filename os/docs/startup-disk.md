# Switching between MakepadOS and macOS

On Apple silicon the window manager can restart the Mac using its configured
startup disk. To return to macOS from MakepadOS, first make macOS the default
and boot MakepadOS for one session.

## Set up the round trip in macOS

1. Open **Startup OS** in the MakepadOS Installer after finishing Recovery
   activation. Check **Starts by default**. If needed, choose **macOS** and
   **Set as Default**. Authorize the change with a Mac owner account and
   verify that the badge shows macOS.
2. Save your work. To keep macOS as the default, shut down and hold the
   power button until startup options appear. Select **MakepadOS** and
   continue. See [Apple's one-time startup selection](https://support.apple.com/en-ie/guide/mac-help/mchlp1034/27/mac/27).
3. In MakepadOS, save your work and open the Apps launcher or press
   **Super+Esc** for the System menu. Choose **Restart to Startup Disk**,
   then **Restart now**. The first selection opens a confirmation with
   **Cancel** selected. A restart ends running apps and their Linux VMs.

The installer uses the [macOS startup disk helper](../platforms/apple/installer/src/boot_select.rs).
It verifies permanent changes against the reported default. On Apple
silicon the installer directs **Next boot only** to startup options
because the macOS manual for `bless` lists `--nextonly` as EFI-only.
The installer blocks that request before authorization. For a permanent
switch, choose **MakepadOS**, clear **Next boot only** and use
**Reboot into MakepadOS**. The next ordinary restart will also start
MakepadOS.

## Bring your Bluetooth devices with you

Connect your keyboard, mouse or trackpad over Bluetooth in macOS before
installing MakepadOS. If you pair a device again, reconnect it and choose
**Sync Bluetooth & Fleet Keys** in the installer before switching systems.

The administrator prompt authorizes the installer to write to the MakepadOS
disk. Each device has its own pairing key in macOS Keychain. The installer
requests those keys separately, so a keyboard and a trackpad can produce
two more prompts. macOS decides which requests need approval.

Sync skips disconnected devices and preserves their saved pairings.
Check the number of connected inputs verified in MakepadOS-Store. If a
key was unavailable, reconnect the device in macOS and retry Sync. Ordinary
updates reuse the saved pairing database when available.

In a logged-in macOS session, the installer's executable accepts
`--startup-status` to print the default and activation state and
`--sync-host-assets` to run Sync. Approve prompts on that Mac. Keep
passwords out of command lines and the USB console.

## What the restart does

The [resident WM host](../relax_host/src/app_boot.rs) checks the board, boot
domain and main thread before allowing the request. The Apple kernel accepts
only a normal restart. Its [service loop](../kernel/src/arch/arm64/board/apple/apple_jit.rs)
quiesces I/O, flushes the runtime store and resets the machine. Firmware
chooses the next system. MakepadOS has no startup disk selector and leaves
NVRAM, LocalPolicy and the macOS volumes alone. If MakepadOS is the default,
a normal restart starts MakepadOS again.
