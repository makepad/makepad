---
doc_id: apple.usb-c-and-el2
platform: apple
last_verified: 2026-12-12
revision: 3
confidence: VERIFIED-HW
upstream_baseline: "Owned T8132 boot console, MakepadOS Stage-1 v17 and Apple kernel"
applies_to: "T8132, J773g, mBoot-18000.161.10.702.4"
---

# USB-C recovery and the M4 EL2 handoff

[VERIFIED-HW] On this board an owner-authorised MakepadOS Stage-1 receives
control from iBoot at EL2 with translation off. The same USB-C cable carries the
boot log and recovery requests across both stages. The serial device can
disappear and re-enumerate at each handoff.

## Identify the running stage

Connect the target's device-capable USB-C port to a second Mac with a data
cable. The observed port was `usb-drd0`. Look for a CDC ACM serial device
matching `/dev/cu.usbmodemMAKEPAD1*`. Choose the intended device explicitly
and set `DEV` to its path. Run only one serial client at a time.

| Observation | Meaning | Next action |
|---|---|---|
| `MAKEPAD1 T8132 EL2 MMU=0` | Stage-1 loader | Send an Image or let the embedded kernel start |
| `MAKEPAD1 Stage-2 rescue ready`, then `EL=2 MMU=on VHE=true` | Expected VHE kernel console | Check the port probe and SMP report |
| `EL=1 MMU=on VHE=false` | Kernel running at EL1 | Check the incoming EL and boot image |
| `Apple-HV`, EL2 with MMU enabled | Separate tracer image | Use the tracer protocol. The normal OS has yet to start |
| `hotload_ready=false` | A warm kernel transfer is unavailable | Check the cold-rescue capability or reboot to Stage-1 |

For a normal boot, open `apple-img tty "$DEV"` and listen. Stage-1 v17
allows three seconds from the start of its USB service loop before booting
the verified embedded `MKPKRN01` payload. USB enumeration alone leaves that
timer running. **Even a ping during this window holds the loader for the
rest of that boot.** To resume automatic boot, send `apple-img reboot "$DEV"`,
then listen passively. Reopen the tty after each disconnect.

For an interactive check, close the tty and run `apple-img ping "$DEV"`.
Record the stage, chip ID, EL, MMU state, readiness flags and boot epoch.
After a reboot, expect the same chip and a new epoch. An old tty path by
itself does not identify a new boot.

## Choose a recovery operation

These commands assume an already authorised loader. They do not install or
replace the iBoot-selected Stage-1 payload.

| Host command | Destination and lifetime |
|---|---|
| `apple-img hotload "$DEV" Image` | Transfer a 16 KiB-page AArch64 kernel for this boot. Stage-1 generates the FDT from the live Apple device tree. An active A/B slot can still select a different kernel after the mount |
| `apple-img ram-store "$DEV" store.img.lz4` | Start a temporary store from Stage-2 while the GPU is cold. Reboot to return to persistent storage |
| `apple-img ram-store "$DEV" store.img.lz4 --follow` | Keep the port open after the acknowledgement and stream startup logs without toggling DTR |
| `apple-img refresh-system "$DEV" store.img.lz4` | Update the system on a mounted persistent store and stage the inactive kernel slot. Requires a cold Stage-2 with refresh support |
| `apple-img flash-store "$DEV" store.img.lz4` | **Replace the MakepadOS store** through Stage-2. The target acknowledges the flashed length and reboots on success |
| `apple-img reboot "$DEV"` | Restart the target and reopen the initial loader window |
| `apple-img trace "$DEV" on` | Reset timing counters and begin a Stage-2 capture |
| `apple-img trace "$DEV" status` | Report the capture state and elapsed time |
| `apple-img trace "$DEV" off` | Stop recording and retain the counters until the next capture or reboot |
| `apple-img trace "$DEV" dump` | Read event and per-CPU timing over the same USB connection |
| `apple-img trace "$DEV" gpu` | Export a stopped [AGX capture](../../gpu-profiling.md) as JSON Lines |

### Refresh an existing installation

Use a trusted MKPLZ401 release tested in RAM. Verify the embedded loader can
hand off to the selected slot before updating. An older embedded kernel can
refuse a handoff while the display owns DMA. Keep USB recovery available.

The refresh command verifies the image digest, mount, resident ELF and kernel.
It publishes the base Git pack and refs, JIT resident, ARM64 guest kernel and
initramfs, inactive kernel and trial metadata in one copy-on-write transaction.
It preserves unrelated keys, including settings, pairing records and firmware.
An existing trial, staged self-update or conflicting source overlay blocks the
operation. If the device rejects this command, do not substitute `flash-store`.

The loader charges each handoff attempt before jumping. A matching kernel
recognizes the charged attempt, including the final try. Check for the
`[boot-ab] committed slot` message after the desktop presents. **Automatic
rollback switches only the kernel.** The new source and JIT resident remain
shared, so verify their compatibility with the fallback kernel as well.

### Diagnose a hitch

Wait for Stage-2 before sending any command. Even the trace client's initial
Ping holds Stage-1 in its loader. Close the tty reader first. Run `trace`
with `on`, reproduce the hitch while continuously moving a window, then
use `off` and `dump`. Capture is off at boot. The probes only update memory.
An active dump is a best-effort snapshot. No keystrokes or pixels are recorded.

All times are in microseconds relative to capture start. `gap_us` is the
longest interval between two observed events and `gap_at_us` is its end.
Check `last_us` against elapsed time too, since an ongoing stall has no
second event yet. Compare the kernel service loop, physical input batches
(counted by event), application polls and events consumed. Compare completed
renders (`scanout`), submissions accepted by HDMI (`display`) and swaps
confirmed on screen by D590 (`displayed`). A faster renderer can replace
a waiting frame before submission. The scaler, encoder and service stages
report peak durations. Idle displays, idle CPUs and absent input can have long gaps.
The CPU rows show timer ticks and scheduler dispatches independently.
The reply reports omitted rows when the USB frame fills.

For late input or HDMI, start with the `sleep` peak. The service thread
runs at UI priority on the boot CPU and requests up to one millisecond of
sleep between iterations. A longer measurement includes the time to run
again. Compare it with the `console`, `dcp` and `devices` peaks and that
CPU's dispatcher gaps. An interrupt can request a reschedule during a
guest's kernel callback. The switch is deferred in the upper half to
protect kernel state. Scaler and encoder completion waits check for that
request between register accesses while retaining the frame lease.
Hardware reset and guarded register transactions keep their own timing.

### Loader readiness

The running JIT owns the GPU and secondary cores. It clears warm kexec
readiness and advertises `APPLE_COLD_RESCUE`. For `hotload` the host tool
then reboots and catches the next loader. For `ram-store` it waits passively
for the Stage-2 marker before pinging. The host checks both the chip and
the changed boot epoch. If only warm readiness is clear, return to
Stage-1 explicitly. A successful transfer acknowledges receipt. Check the
next boot log for the kernel, store and first WM frame.

The wire limit is 256 MiB per store upload. A raw store must fit that
limit. A compressed `MKPLZ401` image can expand to 1 GiB and must describe
a whole number of 4 KiB store blocks. The kernel validates the image and
restricts ANS writes to the GPT partition of type
`4D4B5053-544F-5245-8D01-4D414B455041`. Stop on an absent or unverified
store. Never substitute a raw disk, APFS, ISC or Recovery volume.

### Prepare a replacement store

A full flash replaces configuration, source caches and other omitted files.
The resident kernel preserves valid Bluetooth bonds from the mounted NVMe
store when the replacement has no pairing database. This runs on the target.
An older kernel, an unmounted rescue target or a retry after a failed write
may have no such protection. An explicitly supplied database takes precedence.
Keep a private copy of target assets before flashing. Use the target's [fleet identity](../../../../tools/fleet-identity.md)
and matching hostname. Keep firmware, keys and prepared images local.

- Connect the Bluetooth keyboards and pointing devices you want to use in
  macOS first. The installer requests each connected device's pairing key
  separately. Keychain may ask for approval per device after administrator
  authorization. See [Bluetooth setup](../../startup-disk.md#bring-your-bluetooth-devices-with-you).
- The installer caches the export on the target's MakepadOS-Data volume at
  `etc/bt/paired.bin` and optionally `etc/bt/bd_addr`. The installer’s **Sync Bluetooth & Fleet
  Keys** also merges and verifies the pairings in a dedicated, owned
  MakepadOS-Store. Check the reported count. A stub without that partition
  only gets the Data copy. Older installers only updated Data during Sync.
  A full Update with a store image also imports the pairings.
  When the runtime database is missing, the kernel can recover a matching
  cache from [unencrypted installer Data](installer-data.md). Encrypted
  metadata requires running Sync from macOS on that Mac. To do this from
  the target Mac's shell, run the installer executable in the signed bundle
  with `--startup-status`, then `--sync-host-assets`. The latter uses the
  same authorized operation as the Sync button. Check for a positive
  verified pairing count in MakepadOS-Store. Neither command restarts
  the Mac. See [Switching systems](../../startup-disk.md). For an offline image,
  import its private export with
  `apple-img stage-bt-keys --from-xml-dir "$EXPORT" --into-store "$STORE"`.
- To restore a saved database, use
  `apple-img patch-store --store "$STORE" --put "/etc/bt/paired.bin=$BONDS"`.
  Include the target's matching `/etc/bt/bd_addr` if it had an override.
  A database from the computer driving the cable belongs to that computer.
- Check the target log for controller startup, address match and the
  expected Classic and LE counts. A successful firmware boot with
  `paired=0` confirms only the controller. It provides no keys to reconnect.

[VERIFIED-HW] After re-pairing a keyboard and a trackpad in macOS, Sync
verified fresh Keychain entries for both. After a normal macOS restart
and a USB kernel load, Stage-2 reported `bd_match=true`, read the merged
database, authenticated both peers and opened encrypted HID channels.
The installed Store and the installer Data volume stayed in place.

To check input separately, close the serial reader, turn tracing on and
move the physical trackpad, click and tap Shift. Turn tracing off and
dump the counters. The `input` row counts hardware events including USB
input, so leave other attached devices idle. The `poll` row counts reads
even when empty. A DeskLink pointer takes a separate path. Confirm cursor
motion and a focused window's response as well as the counters.

For an unbonded HID device, select the exact peer in a private store image.
Use the address printed by the device or a trusted discovery session.
Put the device into pairing mode before boot. For a Classic peer run

```sh
apple-img patch-store --store "$STORE" --put-str "/etc/bt/pair-once=classic $PEER"
```

For LE use `le-public` or `le-random` according to its address type. The
kernel consumes a valid request once before initiating pairing. Type any
six-digit passkey shown on the USB console on the **selected keyboard** and
press Enter. Reboot and check the bonded counts. If the device still holds
an obsolete key, clear that pairing on the device before retrying. Keep the
resulting database private and include it when preparing replacement media.

## What runs at EL2

[VERIFIED-HW] The v17 console reported `CurrentEL=2  SCTLR.M=0` and
`boot_args` revision 3, version 2. Stage-1 reads the boot arguments from
`x0`, resolves the ADT and reserves the loader, boot arguments, ADT,
framebuffer and firmware-owned ranges. Its hotload arena requires EL2,
translation off and a valid DRAM map. The DWC3 device uses DART-mapped
USB buffers. Stage-1 quiesces USB before branching with the FDT physical
address in `x0` and zero in `x1` through `x3`.

[VERIFIED-HW] The earlier OS log showed ten online CPUs and nine remote
IPI replies. Its `EL=1 MMU=on` text and the EL1 field in older Stage-2 ping
replies were constants. They cannot establish the running exception level.

[PROVISIONAL] The [kernel entry](../../../kernel/src/arch/arm64/entry.rs)
records `CurrentEL` before configuring translation. At EL2 the Apple build
requests `HCR_EL2.E2H` and `TGE` and checks their readback. With both set,
the host remains at EL2 and uses 16 KiB mappings. The physical timer access
selects CNTHP. The host FIQ handler acknowledges timer and fast IPI sources
independently. The guest EL1 timers are stopped and gated until guest entry.
Without VHE the kernel uses EL1. Entry at EL1 has no way to acquire EL2.

The [kexec trampoline](../../../kernel/src/arch/arm64/board/apple/apple_kexec.rs)
disables translation and branches at the current EL. Replacing an EL1 kernel
in place therefore gives the next kernel EL1 too. Boot from an authorised
EL2 loader to qualify the VHE path. [Secondary entry](../../../kernel/src/arch/arm64/board/apple/apple_smp.rs)
checks each CPU's level before installing the shared translation tables.
A mismatched CPU parks and reports `host EL mismatch` through the boot mailbox.

[UNKNOWN] For hardware qualification, record the passive boot log after
cold entry and again after a same-level kexec. The expected VHE diagnostic is
`[boot] entry=EL2 EL=2 MMU=on VHE=true AppleEl2Port=true`. A false port
probe requires checking VHE readback, the hardware GIC field and support
for 16 KiB stage-2 granules. Confirm SMP and IPI counts, scheduler join,
store mount, display, GPU and USB service, then boot a Linux guest.

Use the matching `apple-img` build. USB and network ping replies encode
EL in bits 1:0, translation in bit 2 and a translated Stage-2 VHE host
in bit 8. The tracer has its own bit 6. An unmarked translated EL2 reply
cannot authorise hotload. Bit 8 describes the host mode independently of
the hypervisor port probe and the hotload permission.

The optional [EL2 tracer](../../../platforms/apple/hv/src/main.rs) is a
separate hotload payload. It retains EL2, establishes its own translation
and uses stage-2 translation for a guest. Here “Stage-2 kernel” denotes a
boot stage. “Stage-2 translation” denotes an ARM address translation stage.
The desktop also supports [Terminal Linux guests](../../terminal-linux.md) with SoftVM. See the [EL2 hardware notes](../../../../docs/hw-specs/apple-m4-el2-gxf-sptm.md)
and [T8132 device facts](../../../../docs/hw-specs/apple-m4-t8132.md).

## Diagnose slot selection

The embedded kernel mounts the verified store and checks `/boot/active_slot`
and any pending trial before starting the display. It verifies
`/boot/slot_a/Image` or `/boot/slot_b/Image` and compares its immutable text
with the running image. Expect `already running slot A kernel` for a match,
or a chainload followed by the matching slot on the next entry.

The selected kernel records the remaining trial count before launch.
Only a verified image whose immutable text matches the running kernel can
be promoted. The service waits for a successful present, WM first-frame
notification and source verification. An app failure vetoes promotion.
A rejected handoff leaves the prior kernel ineligible to confirm the trial.
See [workload isolation](../../isolated-workloads.md) for what a resident
EL2 monitor would change.

On boards with SMP enabled, check the firmware CPU inventory, online and
IPI acknowledgement counts and the scheduler join. An incomplete release
blocks desktop startup. Never reuse the stack or launch record of a CPU
whose state is unknown. A persistent boot can record `/boot/smp_retry`
and try a hardware restart once. A repeated failure keeps USB recovery
available. A complete scheduler join clears the marker. Check the startup
disk before testing, since a hardware restart returns to firmware.

If the log says `display shutdown incomplete` and `DMA retained`, kexec
refused the transfer. An older embedded kernel may initialise DCP before
checking the slot. Updating a slot cannot change that earlier decision.
Hotload the corrected kernel to test it. For unattended boots, refresh the
embedded kernel through the authorised installer and verify a reboot with
no host request. Never bypass the DMA ownership check.

After a refused handoff the kernel starts `/sys/makepad-jit.elf` only when
the PAL version in its `MKPJID01` descriptor matches its own; an image
without a descriptor decides at its own entry. For a mismatched image or
an unresolved trial it records `/boot/handoff_retry` and restarts the
hardware once. If the handoff is refused again it logs `needs PAL vN, this
kernel provides vM` and stays in recovery over USB-C and Ethernet, as it
does at once without a stored image. A boot that runs the selected kernel or
starts the resident clears the marker. An unresolved trial is not held:
the watchdog boots it again and its tries run out into a rollback.

A headless rescue loop feeds the watchdog only while it means to stay: a
screen, a recovery it chose, a pending automatic boot, or a host command
(USB `Ping` or an upload). Enumeration, an open serial port or a loaded OTA
key does not hold it, so a read-only console never strands a failed boot.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Qualify each board and firmware independently. Record entry EL,
MMU state, device port, reservations and a passive boot before applying
these observations to another variant. The loader's entry state alone
does not establish the execution policy for a different boot target.

## Revision Log

- 2026-12-21 · r3 · Documented VHE cold and warm entry diagnostics and the Stage-2 ping marker.
- 2026-12-12 · r2 · Verified per-device Keychain sync, encrypted HID connections and USB timing capture.
- 2026-12-12 · r1 · Recorded the T8132 USB-C recovery sequence, storage boundaries and EL2 to EL1 transition.
