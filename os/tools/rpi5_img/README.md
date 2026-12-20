# Raspberry Pi 5 media

The **Raspberry Pi 5** tab in MakepadOS Installer builds an SD image, writes
and verifies a card in a removable USB reader, or exports an SSH trial kit.
Dry Run uses temporary files and removes them afterwards. Turn it off to
keep an image or kit. A card write erases the entire card.

Use a trusted checkout. Building the kernel, resident and cache can execute
code from the checkout. Images and kits include all tracked files at HEAD,
including the separate commercial checkout when present. Keep the outputs
private. Use new paths outside the source tree for exported files.

## Build the tools

From the repository root with the workspace toolchain already available,
run the following commands. Adjust the binary paths if using a custom Cargo
target directory.

```sh
cargo build --offline --release --manifest-path os/tools/rpi5_img/Cargo.toml
cargo build --offline --release --manifest-path os/tools/jit_prewarm/Cargo.toml
export MAKEPAD_JIT_PREWARM="$PWD/os/tools/jit_prewarm/target/release/jit-prewarm"
PI_TOOL="$PWD/target/release/makepad-rpi5-img"
```

The installer also accepts `jit-prewarm` on PATH. The tool builds
`os/kernel` for `aarch64-unknown-none` with `board-rpi5` unless given
`--kernel` with a flat ARM64 Image or linked MakepadOS kernel ELF.
For a normal card, supply a matching Pi-enabled static MakepadOS resident
with `--jit-elf`. If omitted, the tool builds `os/jit_host` with the
`relax` feature and the checkout's configured `aarch64-unknown-linux-gnu`
cross-linker. A graphical session requires Pi support in that resident.

## SD card

Use your own stock `bcm2712-rpi-5-b.dtb`. It can be selected on the mounted
card before erasing it. No vendor firmware or device tree ships with this
tool. Omitting `--dtb` selects a bare EEPROM test with `os_check=0` and
`device_tree=`. Normal startup requires a peripheral tree.

```sh
"$PI_TOOL" build-sd-image --repo . --kernel "$KERNEL" --dtb "$DTB" --jit-elf "$JIT_ELF" --out pi5.img
"$PI_TOOL" write-sd --image pi5.img --dry-run
"$PI_TOOL" write-sd --list
```

Set `CARD` to the exact whole-device name from the list after checking the
model and capacity. The first command below tests capacity and simulates
the write. The second erases and verifies that drive. Keep the card and
reader connected throughout. The shared installer helper checks the drive
again at elevation, writes partition tables last and compares SHA-256 on
readback.

```sh
"$PI_TOOL" write-sd --image pi5.img --device "$CARD" --dry-run
"$PI_TOOL" write-sd --image pi5.img --device "$CARD" --confirm-erase "$CARD"
```

The MBR has a 256 MiB FAT32 boot volume at LBA 2048 and a 1 MiB-aligned
Store partition. The board probes for the Store superblock at the partition
start. The Store holds Git pack extents, the resident, cache entries and an
MPFS home image (128 MiB by default, configurable with `--home-mib`).
`--stage1 FILE` adds a recovery kernel. With `--recovery`, normal boot
selects stage 1 and a trial selects `makepados.img`.

## Source and prewarm

The packs contain the HEAD commit, trees and blobs of Makepad and, if
present, `apps/commercial`. They omit earlier history, untracked files and
submodule contents. The standard library mounts from the base pack.
Prewarming requires clean tracked sources matching the packed revisions.
It asks Cargo for every packed workspace library and binary, including
targets outside the default members. Build scripts, proc macros, tests,
examples and independent workspaces are outside this target set.

The producer runs once per target for `aarch64-linux-lse`, using reachable
bodies for binaries and declarations for libraries. It reuses the host
cache in `target/jit-prewarm`. The current resident automatically imports
the window manager baseline from `/cache/jit_baseline.seed`. The other
sealed seeds and their index live under `/cache/repo/`. They require a
consumer that selects the matching app and target. Empty targets appear
in `manifest.tsv`. Producer errors stop the build. Use `--no-prewarm` to
explicitly choose a cold build.

## One-shot SSH trial

On a Pi already booting Raspberry Pi OS with SSH, use a single FAT boot
partition mounted at `/boot/firmware`. The kit requires its stock Pi 5
device tree. Set `PI` to your SSH destination. From the build machine run

```sh
"$PI_TOOL" stage-tryboot --repo . --kernel "$KERNEL" --out pi5-trial
scp -r pi5-trial "$PI":
ssh -t "$PI" 'cd pi5-trial && sudo sh ./deploy-tryboot.sh'
```

The POSIX script backs up any previous trial files, carries local
settings into the trial and installs only `makepados.img` and
`tryboot.txt`. It leaves the stock device tree, default `config.txt` and
partition table alone. The Store packs stay in the kit directory. A Pi
with only Raspberry Pi OS can test kernel bring-up this way. Running the
resident also requires a MakepadOS Store.

The script prints the reboot command and waits for you to run it separately
on the Pi.

```sh
sudo reboot "0 tryboot"
```

The following reset selects Raspberry Pi OS again. Automatic recovery from
a hang depends on the kernel reaching the point where it arms PM_WDOG.
For retained logs, record the UART address printed after `retained log at`.
The script prints a command to read 64 KiB from that address after a warm
reset and decode intact records using Python 3. This requires retained RAM
and permission to read that region through `/dev/mem`.
