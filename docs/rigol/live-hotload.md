# MakepadOS on the Rigol DHO800/DHO900: signed packages, install and live hot-reload

This guide is for owners of a Rigol DHO800 or DHO900 oscilloscope who want to run MakepadOS on
it, and for developers who change `makepad-dso` (the oscilloscope app) live over Ethernet, by
hand or with a coding agent. It covers:

1. how MakepadOS runs on the scope;
2. signed `.mkp-dho900` release packages: making, checking and inspecting them;
3. installing with the MakepadOS Installer or `dho900-img` (USB stick and Ethernet), and going
   back to the stock firmware;
4. live hot-reload of `makepad-dso` over Ethernet;
5. working with an AI coding agent, and sharing what you changed.

The board details (boot chain, partitions, the four ways back to stock) are in
[`os/docs/hw/dho900/USB-BOOT-GUIDE.md`](../../os/docs/hw/dho900/USB-BOOT-GUIDE.md).
Example addresses here are documentation addresses (`192.0.2.10`); use your scope's own.

## 1. How MakepadOS runs on the scope

- **Dual boot, stock firmware kept.** The stock U-Boot on the internal microSD stays. A one-time
  Ethernet install backs up the stock partitions, writes the MakepadOS recovery loader into the
  `recovery` partition, writes two strike-record sectors in `misc` and, as its last step, flips
  the four-byte boot selector from `KRNL` to `MKPB`. It never changes `uboot`, `trust`,
  `parameter`, the pristine `backup` partition or the `rigol` factory calibration.
- **The store.** The recovery loader (Stage-1 and the factory Stage-2) mounts the MakepadOS
  store from the stick in the front USB-A port (or, optionally, from a store file on the
  internal storage). The store holds the compressed Relax JIT host, the standard library and
  the source of the apps as git packs (`/src`), plus any source overlays (`/overlay/src`).
- **The app.** `makepad-dso` is compiled on the scope by the Relax JIT from that source and
  cached in the store. MakepadOS splits the RK3399's cores: the two Cortex-A72 cores run the
  hard-real-time UI and the FPGA acquisition path, the four Cortex-A53 cores run the Relax JIT.
  With a warm cache the scope boots into `makepad-dso` in about 3.9 s.
- **Rollback.** Every boot is counted in the A/B strike records. The installer uses
  `max_strikes=3`: after three boots that do not reach a healthy MakepadOS (or three power
  cycles, each switched off within 21.5 s), the fourth power-on restores `KRNL`, chirps three
  times and starts the stock Rigol firmware. The front-panel `Default` key at power-on, the
  in-app **Reboot to Stock Rigol** and `dho900-img uninstall` lead back too (USB-BOOT-GUIDE §4).

## 2. Signed release packages (`.mkp-dho900`)

A release is one file that anyone can check before it touches a scope:

```text
"MKPRIG01" | manifest_len (u32 LE) | manifest (UTF-8 JSON) | signature (64 B) | payload blobs
signature = Ed25519(release key, "MKPRIG01" || manifest_len || manifest)
```

The manifest names the release (`version`, `board` = `"dho800-dho900"`, `created_unix`,
`min_recovery_version`, `release_notes`) and every blob (`name`, absolute `offset`, `len`,
`sha256`, `compression` = `"none"` or `"lz4"`). The usual entries:

| Entry | What it is |
| --- | --- |
| `stage1-recovery.img` | the recovery loader for the Ethernet install (optional) |
| `stage2-kernel.img` | a kernel update for the store (optional) |
| `makepad-jit.elf` | the Relax JIT host, stored as an `MKPLZ401` LZ4 container |
| `std-bundle` | the standard library bundle |
| `makepad.pack` | the source of the apps (git pack) |
| `commercial.pack` | the commercial app sources (optional) |
| `jit-cache.pack` | compiled code for the store: an `MKPPOOL3` archive, or a CodeDB bundle (optional) |
| `jit-qualification.bin` | the observed launches of that archive, `MKPREL03` (optional) |
| `live-hotload.md` | this guide, shipped with the release (optional) |

A package never carries Rigol partitions, the calibration of a particular scope or an OTA key.
`min_recovery_version` is informational: it is recorded and shown, and nothing enforces it yet.

Checking is strict and in this order: the Ed25519 signature over the exact header and manifest
bytes (canonical `S`, canonical points, no small-order keys), then the manifest (a strict JSON
reader: known keys only, whole numbers only, no duplicate keys, at most 8 levels deep and 256
members per object or array), then the layout (safe plain file names, unique even when case is
ignored; every byte after the signature belongs to exactly one entry: no gaps, overlaps or
unsigned tail), then the SHA-256 of every entry, streamed from the file. Nothing in a package is used before all of
that passes. The code is `os/tools/dho900_img/pkg` (pure Rust, no external crates).

### Build the tool

```sh
cargo build --release --manifest-path os/tools/dho900_img/Cargo.toml
# the binary: os/tools/dho900_img/target/release/dho900-img
```

### Make a release key, once

```sh
dho900-img keygen --out-secret release.key --out-public release.pub
```

`release.key` is written with mode `0600` and never overwrites an existing file; keep it
offline. `keygen` reads `/dev/urandom`, so it runs on macOS and Linux only. `pack` refuses a key
file that is not a regular file or that group or others can read, and takes the key only from a
file, never from the command line. Publish the 64 hex digits in `release.pub`.

### Pack and sign a release

```sh
dho900-img pack --out MakepadOS-1.0.0.mkp-dho900 --sign-key release.key --version 1.0.0 \
  --recovery recovery.img --kernel kernel.Image \
  --jit-elf makepad-jit.elf --std-bundle std.bundle --git-pack makepad.pack \
  --commercial-pack commercial.pack --notes "What changed" \
  --hotload-doc docs/rigol/live-hotload.md
```

`--jit-elf`, `--std-bundle` (a bundle file or a source directory) and `--git-pack` are
required; `--recovery`, `--kernel`, `--commercial-pack`, `--notes`, `--min-recovery`,
`--hotload-doc`, `--warm-store`, `--jit-cache` and `--qualification` are optional. `--recovery` is needed for Ethernet installs, and it must be the
generic loader: `pack` refuses a recovery image whose device tree carries `mkp_ota_key=`, because
every install puts the scope's own key in (section 3). Without `--commercial-pack` the stick
boots MakepadOS without `makepad-dso`, and the installer says so.

Each input is checked as it is read: the recovery image as the stock loader would, the kernel as
an arm64 `Image`, the JIT host as an ELF64 little-endian AArch64 executable (also when it comes
already packed as `MKPLZ401`), the git packs and the bundle by their headers. The JIT host is
LZ4-compressed, and the finished package is verified again before it is published. Set
`SOURCE_DATE_EPOCH` for a reproducible `created_unix`.

**Shipping compiled code.** `jit-prewarm` builds it on a computer from the exact release
inputs (`os/tools/jit_prewarm/README.md`):

```sh
jit-prewarm --jit-elf makepad-jit.elf --app dso --target aarch64-linux-llsc \
  --git-pack makepad.pack --commercial-pack commercial.pack --std-bundle std.bundle \
  --cache-dir target/jit-prewarm --out pool.v3 --out-codedb codedb.bundle
dho900-img pack --out MakepadOS-1.0.0.mkp-dho900 --sign-key release.key --version 1.0.0 \
  --recovery recovery.img --kernel kernel.Image \
  --jit-elf makepad-jit.elf --std-bundle std.bundle --git-pack makepad.pack \
  --commercial-pack commercial.pack --pool --jit-cache pool.v3
```

`pool.v3` is one `MKPPOOL3` archive. `--pool` insists on one, and `pack` checks every block of
it, its CPU partition, and that its apps were built from the other inputs. The package signature
covers it, and with it the root hash that covers its own bytes. An install stores the file as it
is under `/cache/release/`, checks it while it streams, selects it only once all of it checked
out, and keeps the archive it replaces for a rollback. The JIT checks the root again at launch.
A release for another JIT build, source revision or CPU is refused, and the scope compiles as it
would without one.

`--qualification FILE` adds the launches observed of that archive (`MKPREL03`). With `--strict`
every app in it must be complete at O3 and have one.

A reference store can stand in for the file. `--warm-store IMAGE` compares its JIT, standard
library and source packs byte for byte with the package inputs, then takes its CodeDB, or with
`--pool` its installed archive. To export either on its own, run

```sh
dho900-img export-jit-cache --store makepad_store.img --out pool.v3 --pool
```

`--store` is a store image (an internal `makepad_store.img`) or a stick image from `usb-make` or
`install-pkg --usb-out`; the export only reads it. What the scope compiled itself stays on the
scope: neither form exports it.

On a successful cold cache refresh, the Rigol schedules the primary app after first
frame. An unchanged warm boot skips this automatic pass. An explicit
`MAKEPAD_OS_PREWARM_O3` setting takes precedence, including `off`, `all` or a list of app IDs.

### Verify and inspect

```sh
dho900-img verify-pkg MakepadOS-1.0.0.mkp-dho900 --pubkey release.pub
dho900-img verify-pkg MakepadOS-1.0.0.mkp-dho900 --pubkey release.pub --extract out/
dho900-img inspect-pkg MakepadOS-1.0.0.mkp-dho900
dho900-img inspect-pkg MakepadOS-1.0.0.mkp-dho900 --pubkey release.pub
```

`--pubkey` takes the 64 hex digits or the `.pub` file; without it, `MAKEPAD_DHO900_PUBKEY` is
used. `verify-pkg` always needs a key and prints the release's manifest SHA-256: note it when you
review a release, and pass it to `install-pkg --manifest-sha256` so that only that file installs.
`--extract` writes the verified entries into a new folder, hashing each again as it is written;
it never replaces a file and removes what it wrote when anything fails. `inspect-pkg` without a
key prints the manifest marked as untrusted, with control characters escaped, and fails when its
layout or a hash is broken.

## 3. Installing

You need the package, its public key, a USB stick of 4 GB or more, and the scope on your LAN
running its stock firmware (it answers ADB over TCP on port 55555; no separate `adb` is needed).
The order: make the stick, install the recovery loader once over Ethernet, then boot from the
stick.

### With the MakepadOS Installer

Open **MakepadOS Installer** and choose **Rigol DHO800/900** at the top. **Dry Run** is on: it
verifies the package for real, checks the content of every entry the step would use and reads
the local inputs (backup folder, overlay file), then describes the steps on the scope or stick
without writing or sending anything. Untick it for the real run (it stays on when the installer
runs with `--simulate`).

1. Enter the package path and the release public key, then **Verify Package**. The card shows
   the version, the signer, the start of the manifest SHA-256 and every entry. Editing the
   package path or the key clears the card. Every write verifies the file again and runs only
   when it finds the same signer and manifest SHA-256 as the card.
2. **USB Stick:** choose the image file and **Build Bootable USB Stick** (it reads **Build Generic
   USB Stick (no makepad-dso)** when the package has no commercial pack). With an OTA key the
   image file is written readable by you only (`0600`), because the key is in it. Copy the image
   to the whole stick with the commands in USB-BOOT-GUIDE §2 (`dd` on macOS and Linux, a raw
   image writer on Windows), after checking the disk number and capacity.
3. **Ethernet Install:** plug the MakepadOS USB stick into the front USB-A port first (if
   booting from USB). Enter the scope's IP (and ADB port), the stock backup folder (required)
   and, optionally, a security phrase of six words for the scope (left blank, the scope makes its
   own at its first start and shows it under **System → Remote**) and the **MakepadOS address**
   (`192.0.2.20/24`), where MakepadOS answers after the install. **Backup Stock** backs up on its own; **Install
   Dual-Boot (max_strikes=3)** backs up (or keeps the stock backup already in the folder),
   checks, flashes the loader, flips the boot selector last, and ends with `sync` plus a clean
   Android `reboot` so `/data` is unmounted cleanly before U-Boot starts MakepadOS.
4. Wait for the scope to reboot into MakepadOS from the stick in the front USB-A port. The first
   boot fills the JIT cache (with the package's warm JIT cache it starts warm); later boots are
   warm (~3.9 s). **Never yank or cut power while
   stock Android is running:** Android mounts `/data` read-write, so pulling power leaves `/data`
   with a dirty ext4 journal (`EXT4_FEATURE_INCOMPAT_RECOVER` / `DirtyJournal`), and MakepadOS
   will safely refuse to mount `/data` store images. If you ever need to power off from Android
   instead of rebooting, run `reboot -p` cleanly.
5. **Restore Stock Rigol** (while the scope runs its stock firmware) flips the boot selector
   back, resets the strike records, and triggers a clean Android `reboot`. With the backup folder
   it also restores the original recovery partition bit for bit, after checking `recovery.bin`
   against the folder's `manifest.sha256`.

**The backup folder** is written once: a backup goes only into an empty folder, each file is
written whole and renamed into place, the manifest last, and nothing in it is ever overwritten
(symbolic links are refused). A repeat install into the same folder keeps the stock backup
taken before the first install: it checks that the folder holds a complete stock backup (every
file matching `manifest.sha256`, `boot.bin` still `KRNL`, a stock `recovery.bin`) and that the
scope's live `parameter` and `backup` partitions match it. Any other folder content (a partial
or edited backup, one taken after MakepadOS was installed, another scope's) is refused before
the scope is touched.

The installer runs `dho900-img` for every step that writes, so both behave the same. It takes
the tool from `MAKEPAD_DHO900_IMG` (resolved to its real path; it must be an executable file),
else `dho900-img` (`dho900-img.exe` on Windows) beside its own executable, else from the absolute
directories on `PATH`. It passes the OTA key in the tool's environment, never on its command
line.

### With `dho900-img`

Each scope has its own security phrase (see below). Without one, the scope makes its own at its
first start. To choose it now, pass `--ota-key random` (it is printed once), or your own six words:

```sh
read -rs MAKEPAD_OTA_KEY && export MAKEPAD_OTA_KEY
```

```sh
# Dry run: verify the package, check its entries and show what the stick would hold
dho900-img install-pkg --pkg MakepadOS-1.0.0.mkp-dho900 --pubkey release.pub \
  --usb-out makepad-usb.img --dry-run
# The stick image; the store is 2048 MiB unless --size-mib says otherwise (at least 512),
# or larger when the package's warm JIT cache needs more to stay within the JIT's cache budget
dho900-img install-pkg --pkg MakepadOS-1.0.0.mkp-dho900 --pubkey release.pub \
  --usb-out makepad-usb.img

# Ethernet dry run (see below for what it reads and writes)
dho900-img install-pkg --pkg MakepadOS-1.0.0.mkp-dho900 --pubkey release.pub \
  --ip 192.0.2.10 --backup-dir ~/.makepad/dho900-backups/unit-backup --dry-run
# Ethernet install; MakepadOS will answer at 192.0.2.20 afterwards
dho900-img install-pkg --pkg MakepadOS-1.0.0.mkp-dho900 --pubkey release.pub \
  --ip 192.0.2.10 --backup-dir ~/.makepad/dho900-backups/unit-backup \
  --net-ip 192.0.2.20/24 --net-gw 192.0.2.1
# More options: --manifest-sha256, --port (55555), --max-strikes (3),
# --internal-store-mib (0), --net-mac

# Back to stock (scope running its stock firmware): the boot selector, the strike
# records and the stock recovery from the verified backup
dho900-img uninstall --ip 192.0.2.10 --backup-dir ~/.makepad/dho900-backups/unit-backup
```

`install-pkg` refuses everything it can before reading the package (one target only, options
that belong to the other target, the addresses, the strike count, the key format) and verifies
the package and the content of the entries it uses before it builds or connects. With
`--manifest-sha256` it also refuses any file but the release you reviewed. `--usb-out` writes an
image file and refuses a device node.

A package's warm JIT cache goes into the stick's store, or with `--internal-store-mib` into the
internal `/data/makepad_store.img` together with the JIT, the sources and the kernel (laid out
before the scope is touched, uploaded in runs of contiguous blocks, its superblocks last). Either
store must leave the JIT a cache budget (half the store, less copy-on-write headroom) that holds
the whole cache; when it would not, the install is refused with the size that fits.

**The security phrase.** Each scope has one secret: six common words such as
`abacus-ability-above-absorb-zoology-zucchini`, typed with spaces or hyphens in any case. It
signs updates and live pushes, and it admits a computer to the DSO's HTTPS API
(`dso-ai.py pair --phrase`). A key of 64 hex digits still works wherever the phrase does.
`--ota-key` takes either form, falls back to `MAKEPAD_OTA_KEY`, and `--ota-key random` makes a
phrase and prints it once. It is optional for a stick and for an Ethernet install: it goes into
the scope's store (`/etc/ota.key`), an Ethernet install also writes it into the recovery loader's
device tree (`mkp_ota_key`), and an image that holds one is written `0600`. A scope without a
phrase makes its own at its first start. **System → Remote** on the scope reveals the phrase
after a tap on its touchscreen, and replaces it. A release never carries one. The recovery loader travels to the scope over ADB over TCP, which is
plaintext and unauthenticated: install on a LAN you trust, and use a different phrase per scope.

**Two addresses.** `--ip` is the address the scope has now, under its stock firmware: the
installer reaches its ADB there. `--net-ip` (`A.B.C.D/prefix`), `--net-gw` and `--net-mac` set
`mkp_ip`, `mkp_gw` and `mkp_mac` in the installed loader: the address MakepadOS answers OTA
requests at after it boots. Without them the loader keeps the release's network settings. The
two may differ; pick an address that is free on your LAN.

**What the Ethernet `--dry-run` does.** It is a real connection: it switches the scope's `adbd`
to root, then either backs up the stock partitions into `--backup-dir` (when the folder is
empty: the backup files are real and stay) or checks the scope against the stock backup already
there, and checks the `KRNL` interlock. Reading sectors uses temporary files under
`/data/local/tmp` on the scope, removed at the end. It flashes no partition and flips nothing.

`uninstall --backup-dir` checks the whole backup folder as an install does, then refuses a
`recovery.bin` that is not a valid stock boot image or that is a MakepadOS loader, before it
touches the scope. `--restore-recovery FILE` restores one file with the same image checks; when a
`manifest.sha256` lies beside it, the file must be listed there with the same SHA-256.

**Clean reboot (no `DirtyJournal`).** A live `install`, `install-pkg --ip` or `uninstall` removes
its temporary files, runs `sync` and triggers a clean Android `reboot`
(`svc power reboot || setprop sys.powerctl reboot || reboot`) so stock Android unmounts `/data`
and clears its ext4 journal (`EXT4_FEATURE_INCOMPAT_RECOVER`) before U-Boot boots MakepadOS.
Never pull power while stock Android is running; if you need to power off instead of rebooting,
run `reboot -p`.

## 4. Live hot-reload of `makepad-dso` over Ethernet

Once MakepadOS runs, the scope answers OTA requests on its UDP port. Requests other than `ping`
are signed with the OTA key, which the commands read from `MAKEPAD_OTA_KEY` (or `--key`):

```sh
export MAKEPAD_OTA_KEY="$(cat scope.otakey)"   # keep it out of commits and logs
dho900-img ota ping 192.0.2.20                 # unsigned: is MakepadOS up?
dho900-img ota console 192.0.2.20              # the console log
```

Here `192.0.2.20` is the MakepadOS address (`--net-ip` above), not the stock ADB address.

**The loop.** The app's source is `apps/apps/dso` in a Makepad checkout. `apps/apps` is the public,
open-source `makepad/apps` repository, so `makepad-dso` needs no private commercial checkout:
`git clone https://github.com/makepad/apps.git apps/apps` in the Makepad checkout. On
the scope that repository is mounted at `apps/commercial`: the file `apps/apps/dso/src/app.rs` of
your checkout is `apps/commercial/dso/src/app.rs` there. A file stored at
`/overlay/src/<path on the scope>` replaces that file of the packed source.

1. Change a file and check it on the desktop: `makepad check -p makepad-dso`.
2. Send it to the running app:
   `dho900-img ota patch 192.0.2.20 apps/commercial/dso/src/app.rs apps/apps/dso/src/app.rs`.
   There is no reboot. The answer says what became of it, with the compiler's words and the time each step took:
   - **patched live:** the app runs the new code and kept its state. The edit is saved.
   - **restarted in-place:** the change does not fit into the running app (a new struct layout,
     for example). A second copy of the app took it while the first kept running, then replaced
     it. The app's state starts fresh; the kernel, the FPGA and the network stay up. Saved.
   - **refused:** it does not compile, and the app runs on unchanged; or the restarted app ended
     with it, and the app was launched again without it. The edit is not saved.
   - **saved, not running yet:** the running app does not have it. A build script or data
     compiled into the app needs a compile from sources: `dho900-img ota reboot 192.0.2.20`, and
     that boot takes longer. A new module's file waits for the edit that names it.

   `ota patch` takes `.rs` and `.splash` files. A manifest goes with `ota put` to its
   `/overlay/src/` key and needs the reboot too.
3. `dho900-img ota app-status 192.0.2.20` says which run of the app is up, whether it has the
   saved edits, which files those are, and how the last change went.
4. `dho900-img ota restart-app 192.0.2.20` launches the app again in place, with the saved edits.
   `--pristine` leaves them saved but runs the shipped app; `--clear-overlay` deletes them all
   first and cannot be undone.

`ota start-jit` is not part of the loop: it only starts the JIT host when none is running, and
refuses while `makepad-dso` runs.

In the installer, **Live Hot-Reload & AI** still offers **Push Overlay & Warm Reboot**, which
stores the file with `ota put` and restarts the whole scope. That skips the checks above: a file
that does not compile is saved too.

**What it touches.** A patch changes the running app and one key in the MakepadOS store. It never
changes the FPGA bitstream, the boot chain, the stock partitions or the calibration. During a
restart in place the old app loses the scope's hardware first, and only then the new one gets it.

**Errors and recovery.** If the app crashes within 30 seconds of a live patch, the scope takes
that edit back, restores the file's earlier text and launches the app again. If it still fails,
the shipped app runs and the saved edits stay stored, unused. `ota app-status` and `ota console`
(or `ota pstore` for the log kept across a reset) say why. A crash the app causes by driving the
hardware wrongly can still stop the whole scope: power-cycle it then; three quick power cycles
return to the stock firmware (section 1).

**Persistence and reset.** Saved edits survive reboots: a boot launches the shipped app first and
then gives it the edits. Safe Mode always runs the shipped app, and edits sent there are only
saved. To undo one file, patch it with its shipped version. `apps/apps` has its own git history,
so take the file from that checkout at the commit the release was built from, for example
`git -C apps/apps show <commit>:dso/src/app.rs > app.rs`. To drop every edit, run
`dho900-img ota restart-app 192.0.2.20 --clear-overlay`, or `dho900-img ota clear-overlay-src
192.0.2.20` and reboot when the app is not running.

## 5. Customising the scope with an AI coding agent

Claude, Codex or Antigravity can run the loop above for you from your Makepad checkout. The
installer's **Copy AI Agent Prompt** button copies an earlier form with your scope's address, which
reboots the scope for each change. For the loop without reboots, use this one:

```text
You are helping me customise makepad-dso, the oscilloscope app MakepadOS runs on my Rigol
DHO800/DHO900, live over Ethernet.

How it runs
- MakepadOS boots the scope from its own store and compiles makepad-dso on the device with the
  Relax JIT. The source is the git pack in the store (/src); a file stored at
  /overlay/src/<path on the scope> replaces that file. dho900-img ota patch stores it there.
- The app's source is apps/apps/dso (the public makepad/apps repository) in my Makepad checkout.
  On the scope it is apps/commercial/dso. The scope is at <scope IP>.
  The OTA key is in the environment variable MAKEPAD_OTA_KEY: never print it, write it to a
  file or put it in a commit.
- The installed MakepadOS keeps the stock Rigol firmware: after 3 failed boots the scope starts
  the stock firmware again.

The loop for each change
1. Make one small change in my checkout and check it on the desktop: makepad check -p makepad-dso
2. Send the changed file to the running app (no reboot):
   dho900-img ota patch <scope IP> apps/commercial/dso/<path> apps/apps/dso/<path>
   Read the answer. "runs now": the app has it (patched live, or restarted in place) and it is
   saved. "refused": the edit was not saved; fix what the answer says and send it again. "saved, not
   running yet": the answer says why; ask me before you run dho900-img ota reboot <scope IP>.
3. Check the app after each change: dho900-img ota app-status <scope IP>, and
   dho900-img ota console <scope IP> for the log. A patch that crashes the app within 30 seconds
   is taken back by the scope; app-status then no longer lists it.
4. To start the app again without a reboot: dho900-img ota restart-app <scope IP>
   (--pristine runs the shipped app and keeps the edits stored).
5. To undo a file, patch it with its shipped version. apps/apps is its own git repository: take
   the file from the commit the release was built from in that checkout
   (git -C apps/apps show <commit>:dso/<path> > file), then step 2. Never use --clear-overlay
   or clear-overlay-src without asking me: they delete every edit on the scope.

Safety rules
- Change UI, drawing, measurement and analysis code. Never write FPGA, power, clock or
  calibration registers, or values derived from them, unless you show me the exact register,
  the value and the source that documents it, and I say yes.
- Never run dho900-img install, install-pkg, uninstall, kexec, stage, commit or reboot-stock
  yourself; ask me.
- Tell me after each push what changed, how it looks on the scope and how to undo it.

Sharing: when I am happy with a change, write a change report with makepad change-report
(docs/agents/change-report.md). I review and send it myself.
```

**Safety boundaries, in short.** The agent edits app code and patches the running app. Anything that
reaches hardware registers (FPGA, power, clocks, calibration) needs the documented register,
the value and your yes first. Installing, uninstalling and boot-slot commands stay yours.

**Sharing what you changed.** Ask your agent to "send what I changed": it writes a change report
as described in [Change reports](../agents/change-report.md) (the changes as concepts, not
code, anonymised) and checks it with `makepad change-report check <folder>`. You read it and
send it yourself: **Send my changes to Makepad** in the Makepad Runner, or
`makepad change-report send <folder>` at a terminal.
