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
| `jit-cache.pack` | a warm Relax JIT cache for the stick's or internal store's `/cache` (optional) |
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
`--hotload-doc`, `--warm-store` and `--jit-cache` are optional. `--recovery` is needed for Ethernet installs, and it must be the
generic loader: `pack` refuses a recovery image whose device tree carries `mkp_ota_key=`, because
every install puts the scope's own key in (section 3). Without `--commercial-pack` the stick
boots MakepadOS without `makepad-dso`, and the installer says so.

Each input is checked as it is read: the recovery image as the stock loader would, the kernel as
an arm64 `Image`, the JIT host as an ELF64 little-endian AArch64 executable (also when it comes
already packed as `MKPLZ401`), the git packs and the bundle by their headers. The JIT host is
LZ4-compressed, and the finished package is verified again before it is published. Set
`SOURCE_DATE_EPOCH` for a reproducible `created_unix`.

**Shipping a warm JIT cache.** Start with a fresh, disposable store on a trusted reference
scope. Use only the exact release inputs. The export can include artifacts from previous
revisions even after local edits have been removed. Avoid exporting a development store.
Allow background O3 to settle and confirm the startup snapshot was
recorded and flushed. Take a consistent offline copy of the internal store or stick image.
For example, to sign a DSO release with this cache, run

```sh
dho900-img pack --out MakepadOS-1.0.0.mkp-dho900 --sign-key release.key --version 1.0.0 \
  --recovery recovery.img --kernel kernel.Image \
  --jit-elf makepad-jit.elf --std-bundle std.bundle --git-pack makepad.pack \
  --commercial-pack commercial.pack --warm-store makepad_store.img
```

`--warm-store` compares the stored JIT, standard library and source packs byte for byte
with the package inputs. It expects DSO with a commercial pack and WM without one. It
checks the manifest, target, source revisions, empty overlay digest, O3 and snapshot
flags and presence of startup data. The installer copies the resulting cache on USB
and internal installs. The target checks the full seal and can fall back to source.
The host build alone cannot populate a target cache. Startup can still compile new
paths and upgrade lower tiers as the app runs.

On a successful cold cache refresh, the Rigol schedules the primary app after first
frame. An unchanged warm boot skips this automatic pass. An explicit
`MAKEPAD_OS_PREWARM_O3` setting takes precedence, including `off`, `all` or a list of app IDs.

For a separate export step, use `--jit-cache jit-cache.pack` in place of `--warm-store`.
This carries the boot manifest (`/cache/jit_boot_manifest.bin`), code snapshot
(`/cache/jit_code_snap.bin`) and Relax stores (`/cache/relax/...`). This path accepts a
previously exported pack without comparing the reference store to this release.

```sh
dho900-img export-jit-cache --store makepad_store.img --out jit-cache.pack
```

`--store` is a store image (an internal `makepad_store.img`) or a stick image from `usb-make` or
`install-pkg --usb-out`; the export only reads it and leaves out half-written `.tmp` files and
every other `/cache` file. The pack is a sorted key/value table in an `MKPLZ401` container;
`pack` and every install check it strictly (container CRCs and SHA-256, every length, keys only
under `/cache/` with no `..`, no empty segment, no duplicates). The JIT still checks the cache
against the sources, its own build and the host before it uses any of it: with a cache from
another release it recompiles what differs, as after any update.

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
   booting from USB). Enter the scope's IP (and ADB port), the scope's OTA key (required:
   64 hex digits; it goes into the installed loader and signs every later push), the stock
   backup folder (required) and, optionally, the **MakepadOS address** (`192.0.2.20/24`), where
   MakepadOS answers after the install. **Backup Stock** backs up on its own; **Install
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

Each scope gets its own OTA key, made once and kept like a password:

```sh
(umask 077 && head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > scope.otakey)
export MAKEPAD_OTA_KEY="$(cat scope.otakey)"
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

**The OTA key.** `--ota-key` falls back to `MAKEPAD_OTA_KEY`. A release never carries a key: an
Ethernet install requires one and writes it into the recovery loader's device tree
(`mkp_ota_key`); a stick takes one optionally, in its store (`/sys/ota_key`), and its image is
then written `0600`. The recovery loader travels to the scope over ADB over TCP, which is
plaintext and unauthenticated: install on a LAN you trust, and use a different key per scope.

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
`git clone https://github.com/makepad/apps.git apps/apps` in the Makepad checkout. A file stored at
`/overlay/src/<repository path>` replaces that file of the packed source.

1. Change a file and check it on the desktop: `makepad check -p makepad-dso`.
2. Push it: `dho900-img ota put 192.0.2.20 /overlay/src/apps/apps/dso/src/app.rs app.rs`.
   A source overlay is stored as plain UTF-8 text; never add `--lz4`, which packs an ELF
   binary (a JIT host image) as `MKPLZ401` and would leave the source unreadable.
3. Warm-reboot the scope: `dho900-img ota reboot 192.0.2.20`. MakepadOS boots back into
   `makepad-dso` in about 3.9 s with a warm cache, and the JIT compiles the app with the overlay;
   the first boot after a change takes longer while it recompiles.
4. Watch `dho900-img ota console 192.0.2.20`; fix and push again.

`ota start-jit` is not part of the loop: it only starts the JIT host when none is running (in
Safe Mode, or after the host stopped), and refuses while `makepad-dso` runs.

In the installer, **Live Hot-Reload & AI** does steps 2 and 3 with **Push Overlay & Warm
Reboot** (changed file, its path in the repository, the scope's IP and OTA key).

**What it touches.** A push writes one key in the MakepadOS store. It never changes the FPGA
bitstream, the boot chain, the stock partitions or the calibration; the scope's hardware stays
as the running system configured it.

**Errors and recovery.** If the app fails to build or start, the kernel and its OTA service stay
up: read `ota console` (or `ota pstore` for the log kept across a reset), fix the file and push
again. If the scope does not come back at all, power-cycle it; three quick power cycles return
to the stock firmware (section 1).

**Persistence and reset.** Overlays live in the store, so they survive reboots. To undo one
file, push its shipped version to the same key. `apps/apps` has its own git history, so take the
file from that checkout at the commit the release was built from, for example
`git -C apps/apps show HEAD:dso/src/app.rs > app.rs`, then `ota put` it. To reset
everything to the shipped `makepad-dso`, write the release's stick image again.

## 5. Customising the scope with an AI coding agent

Claude, Codex or Antigravity can run the loop above for you from your Makepad checkout. The
installer's **Copy AI Agent Prompt** button copies this prompt with your scope's address:

```text
You are helping me customise makepad-dso, the oscilloscope app MakepadOS runs on my Rigol
DHO800/DHO900, live over Ethernet.

How it runs
- MakepadOS boots the scope from its own store and compiles makepad-dso on the device with the
  Relax JIT. The source is the git pack in the store (/src); a file stored at
  /overlay/src/<repository path> replaces that file.
- The app's source is apps/apps/dso (the public makepad/apps repository) in my Makepad checkout. The scope is at <scope IP>.
  The OTA key is in the environment variable MAKEPAD_OTA_KEY: never print it, write it to a
  file or put it in a commit.
- The installed MakepadOS keeps the stock Rigol firmware: after 3 failed boots the scope starts
  the stock firmware again.

The loop for each change
1. Make one small change in my checkout and check it on the desktop: makepad check -p makepad-dso
2. Push the changed file as an overlay (plain UTF-8 source, never --lz4):
   dho900-img ota put <scope IP> /overlay/src/<repository path> <file>
3. Warm-reboot the scope so makepad-dso recompiles with it (about 4 s):
   dho900-img ota reboot <scope IP>
   (ota start-jit only starts the JIT host when it is not running, as in Safe Mode; it refuses
   while makepad-dso runs.)
4. Read the scope's console: dho900-img ota console <scope IP> — fix and push again if it failed.
5. To undo a file, push its shipped version to the same key. apps/apps is its own git
   repository: take the file from the commit the release was built from in that checkout
   (git -C apps/apps show <commit>:dso/<path> > file), then step 2. To drop every
   overlay, write the release's stick image again.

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

**Safety boundaries, in short.** The agent edits app code and pushes overlays. Anything that
reaches hardware registers (FPGA, power, clocks, calibration) needs the documented register,
the value and your yes first. Installing, uninstalling and boot-slot commands stay yours.

**Sharing what you changed.** Ask your agent to "send what I changed": it writes a change report
as described in [Change reports](../agents/change-report.md) (the changes as concepts, not
code, anonymised) and checks it with `makepad change-report check <folder>`. You read it and
send it yourself: **Send my changes to Makepad** in the Makepad Runner, or
`makepad change-report send <folder>` at a terminal.
