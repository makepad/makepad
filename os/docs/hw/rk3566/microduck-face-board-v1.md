---
doc_id: rk3566.microduck-face-board-v1
platform: rk3566
last_verified: 2027-01-01
revision: 27
confidence: DT-VERIFIED
upstream_baseline: "Flattened device tree, stored boot environment and stock system reports of an owned face-board-v1 robot; Rockchip RK3568 TRM V1.1 and RK3566 datasheet V1.4; ST LSM6DSV16X datasheet DS13510; ROBOTIS XL330 and Protocol 2.0 e-manuals; UEFI 2.9A GPT chapter; Awinic AW2023 datasheet V1.6 (Oct 2023) and AW21009G datasheet V1.3 (Sep 2025)"
applies_to: "MicroDuck robot, face board V1.0: pollen,microduck-face-board-v1, RK3566, 1 GB, eMMC"
---

# MicroDuck face board V1.0

This is a Stage A specification of one board: its wiring, its boot contract and the order in which to bring it up. SoC registers are in [the RK3566 map](rk3566-soc-io-map.md), and servo and IMU protocols in [the peripheral specification](microduck-peripherals.md). Neither is repeated here.

| Tag | Meaning in this file |
|---|---|
| [DT-VERIFIED] | The flattened tree installed on the owned robot shows this property. It proves the property only, not which part is fitted or how it behaves |
| [VERIFIED-HW] | The running stock system on that robot reported it, or its stored configuration contains it |
| [TRM] | Rockchip register manual, mostly through the RK3566 map |
| [DATASHEET] | The manufacturer's datasheet or e-manual for the named part |
| [PROVISIONAL], [UNKNOWN] | As in [the library index](../README.md#evidence-and-licensing) |

Only one kind of fact may appear without a tag: a node's address, size, interrupt, alias, pad, GPIO, clock, supply, label or status, taken from the tree. Those are [DT-VERIFIED]. An untagged instruction to a driver or an operator is a design rule, not evidence.

A first MakepadOS trial has run from slot A and ended back in slot B, without leaving a log. **VERIFY ON HARDWARE** marks what a driver must read back before it depends on it.

This board is not a Radxa ZERO 3W. It has no 40-pin header, and the header wiring, microSD slot, PMIC and wireless sections of the RK3566 map do not apply.

## Identity

| Item | Value |
|---|---|
| Root compatible, in order | `pollen,microduck-face-board-v1`, `pollen,microduck-beta`, `rockchip,rk3566` |
| Model | `Pollen Robotics microduck beta, face board V1.0` |
| CPU | 4x Cortex-A55, PSCI 1.0 through `smc` |
| GIC | GICv3: GICD 0xfd400000 (0x10000), GICR 0xfd460000 (window 0xc0000), ITS 0xfd440000 (0x20000) |

Match the first string. The second also names an earlier board, which can be wired differently.

[TRM] The GICR window is larger than the four frames of 0x20000 each. Walk the frames up to `Last` instead of deriving a core count from the window.

## Memory

| Range | Use |
|---|---|
| 0x0010_f000, size 0x100 | SCMI shared memory with the secure firmware. A node of its own, not under `/reserved-memory` |
| 0x0011_0000, size 0xf0000 | `ramoops` crash log, up to 0x0020_0000. Record 0x20000, console 0x80000, pmsg 0x50000 |
| `drm-logo@0`, `drm-cubic-lut@0` | Base 0, **size 0**. Placeholders that reserve nothing |

- **Skip the two empty reservations.** They must neither reserve page 0 nor make the tree look malformed. `DtbView::reserved_regions()` documents that it skips empty entries. Stage B adds this board's case to its test.
- [VERIFIED-HW] **`ramoops` does not outlive a reset here.** After a plain restart from the stock system into itself the crash log is empty. [PROVISIONAL] The loader's memory setup clears it. A log for the stock system goes [to the eMMC](#boot-log-file).
- [VERIFIED-HW] **The second trial of MakepadOS** brought up all four cores, the interrupt controller and the boot log on the eMMC, whose last record is from 106 ms after the start, at 8 timer ticks. It has no record of the trial's end. MakepadOS then let every wake of the idle boot core put off the tick that feeds the watchdog and ends the trial. [PROVISIONAL] That tick therefore never came and the watchdog reset the board. [VERIFIED-HW] The sixth trial found what wakes the core so often: [a `wfe` after a spinlock does not sleep](rk3566-soc-io-map.md#idle-waits-and-entry-level).
- **The tree on disk has no `/memory` node** and an empty `/memreserve/` block. The loader must supply the banks. Take DRAM only from the tree passed in x0, and stop if it has no bank.
- [VERIFIED-HW] The stock system reports 964 MiB in total. That is what its kernel manages after its own reservations, not a bank size. Do not hard-code it.
- [UNKNOWN] Which ranges the secure firmware keeps. The tree on disk names only the ranges above. **VERIFY ON HARDWARE** from the loader's final tree.
- Keep the SCMI page out of the free list explicitly. No reservation covers it.

## Storage layout

[VERIFIED-HW] The eMMC is `mmcblk0`, 61,194,240 KiB. The microSD controller is disabled in the tree.

| Partition | Size, KiB | Name | MakepadOS access |
|---|---|---|---|
| p1 | 256 | [UNKNOWN] | **Never write** |
| p2 | 32 | [VERIFIED-HW] `uboot_env`, the loader's environment | Read only, but for [one counter](#permanent-boot) in its first sector |
| p3 | 4096 | [UNKNOWN] | **Never write** |
| p4 | 4096 | [UNKNOWN] | **Never write** |
| p5 | 4,194,304 | `rootfs_a`, slot A | Two files in it, [the boot log](#boot-log-file) and [the image](#permanent-boot), and only after [the GPT checks](#partition-table-checks) |
| p6 | 4,194,304 | `rootfs_b`, slot B, stock system | **Never write** |
| p7 | 52,756,463 | `data`, robot state and calibration | **Never write** |
| boot0, boot1 | 4096 each | eMMC hardware partitions | **Never write**, never select |

| Slot | Partition GUID |
|---|---|
| `rootfs_a` | `614e0000-0000-4b53-8000-1d28000054a9` |
| `rootfs_b` | `614e0001-0000-4b53-8000-1d28000054a9` |

[VERIFIED-HW] The loader's own script compares these two GUIDs, so they are constants of the image and not identities of one robot.

[VERIFIED-HW] The loader keeps its environment in p2, one copy and no second one: 32 KiB at byte 0x3f8000 of the disk, LBA 8128 to 8191. It starts with a CRC-32 (IEEE, little-endian) of all the bytes after it, and then has `name=value` strings that end in a zero byte each. [VERIFIED-HW] The `partitions` variable in the environment lists a generic vendor layout that does not match this disk. Never derive an offset from it.

### Partition table checks

Matching GUIDs do not make the sector ranges safe: a damaged table can keep both GUIDs and still let p5 reach into p6. All of these must hold before **any** write to p5 or p2, both when the image is first installed from the stock system and in the MakepadOS driver.

1. Primary header at LBA 1 and backup header at the last LBA of the disk: right signature, revision and own LBA, and each names the other. The header size is at least 92 bytes and at most one sector. The disk size agrees with the size the eMMC reports.
2. The entry geometry is valid, before any array is read. The entry size is 128 x 2^n bytes and the entry count is not 0. Count x size, its rounding up to sectors and start + length all use **checked arithmetic**: an overflow is a failure, never a wrapped or clamped value.
3. **There are two independent entry arrays, one on each side of the usable range** (UEFI 2.9A, section 5.3). The first usable LBA is not above the last. The primary array starts after LBA 1 and ends before the first usable LBA. The backup array starts after the last usable LBA and ends before the backup header. Take each position from its own header. Two headers that name the same array fail, even with every CRC correct. **Each side also reserves at least 16,384 bytes for its array, however few entries the header states.** With R = ceil(16384 / sector size), require first usable LBA >= 2 + R and last usable LBA <= backup header LBA - 1 - R, in checked arithmetic. For 512-byte sectors R is 32, so the first usable LBA is at least 34 and the last is at least 33 below the backup header.
4. The CRC32 of each header, and of each entry array over its full stated size, is correct.
5. Both headers agree on disk GUID, usable range, entry count and entry size, and both arrays, each read from its own place, have identical contents.
6. Every used entry has first LBA <= last LBA, both inside the usable range. No two entries overlap.
7. Partition GUIDs are unique. Exactly one entry has the slot A GUID and exactly one has the slot B GUID. They are p5 and p6, with the sizes above.
8. Checked separately from the GUIDs: in the whole table exactly one entry is named `rootfs_a`, and it is p5, and exactly one is named `rootfs_b`, and it is p6. The stock boot arguments select the root file system by `PARTLABEL`, so a second entry with either name is a failure.

Any failure or ambiguity means **read-only**. Never repair the table, and never fall back from one copy to the other in order to write.

### Boot log file

MakepadOS writes its boot log over the sectors of one existing file, `/boot/makepados.log` in slot A. It never changes the file system. This is a contract of ours, not a stock feature. All numbers are little-endian, sectors have 512 bytes, and LBAs count from the start of the disk.

The stock system makes the file before a trial: 64 KiB (any 3 to 256 whole sectors fit), **written and not only allocated**, in one extent, all zero. Then it adds two marks, which name the place the file has. MakepadOS never writes the two sectors that hold them.

| Where | Bytes | Content |
|---|---|---|
| First sector | 0 - 7 | `MKPLOG01` |
| | 8 - 15 | LBA of this sector |
| | 16 - 19 | Sectors in the file |
| | 20 - 23 | CRC-32 (IEEE) of bytes 0 to 19 |
| Last sector | 480 - 489 | `MKPLOGEND1` |
| | 496 - 503 | LBA of the first sector |

Every sector between them is all zero, or one record:

| Bytes | Content |
|---|---|
| 0 - 3 | `MKPR` |
| 4 - 7 | Generation: 1 more than the record written before it, over all boots |
| 8 - 11 | Number of the boot, counted up by MakepadOS from 1 |
| 12 - 15 | Where this text starts in all that the boot has logged |
| 16 - 17 | Length of the text, at most 480 |
| 18 - 19 | Reason of the write: 1 early, 2 progress, 3 fatal, 4 end of the trial |
| 20 - 23 | Milliseconds since the kernel started its clock |
| 24 - 27 | Timer ticks so far. 0 means that nothing feeds the watchdog |
| 28 - 31 | CRC-32 (IEEE) of the sector, with these four bytes 0 |
| 32 on | The text |

- Generation g is in sector 1 + g modulo the number of records, the first sector being 0. New text always goes into new records, over the oldest ones. A write that is cut short therefore loses only itself, and earlier boots stay readable until they are overwritten.
- To read a boot, take its records with a right CRC in the order of their generation. A jump in where the text starts is text that was lost. A last flush writes its newest record first.
- A file that is moved, copied or restored has marks of another place and is refused. Make it again.

MakepadOS writes only if all of these hold. Otherwise it writes nothing and boots on.

1. The watchdog is armed. The eMMC's [clocks run and no reset is held](rk3566-soc-io-map.md#clocks-resets-and-power), which is checked before the controller's first register is read.
2. The controller runs as the loader left it, holds no old error, and has no reset or tuning under way. Its bus width, voltage and mode do not contradict each other, nor the card's mode (`HS_TIMING` [185], low half): 0 and 1 need a host no faster than high speed, 1 may have double data rate, 2 (HS200) needs 4 or 8 lines, and 3 (HS400) needs 8 lines and a host in HS400. Every other value is reserved and refused. The card answers at address 1 or 2 without any error. Only a clean silence leads to the second address.
3. [DATASHEET] In `EXT_CSD`: `DATA_SECTOR_SIZE` [61], `CMDQ_MODE_EN` [15] and `CACHE_CTRL` [33] are 0, and the user area is selected. `EXCEPTION_EVENTS_STATUS` [54, 55] is 0 but for bit 0, the card's wish for time to clean up. With the cache off, a card that is ready again has stored the write.
4. Every partition table check passes.
5. The file system is clean (state exactly 1, no orphan) and has no feature that a writer would have to know and this one does not. With `metadata_csum`, which `mke2fs` sets by default, every checksum on the way is right: superblock, group descriptor, inode, directory block, extent block, block bitmap and inode bitmap. The older `uninit_bg` checksums alone are refused, and so is a directory with an index (`EXT4_INDEX_FL`), which one of a single block does not have.
6. The file has one name, one written extent inside p5 and none of the append-only, immutable and verity flags, and each directory names it once. Every inode on the way is marked as used in its group's bitmap, in a group whose inodes are initialised (`EXT4_BG_INODE_UNINIT` clear), and is not one that holds an extended attribute (`EXT4_EA_INODE_FL`).
7. Every block of the file is marked as used in its group's bitmap, and none belongs to the file system itself: the superblock and its copies with the group descriptors and the room kept for more, the bitmaps and inode table of **every** group (with flexible groups they lie in others), the journal, the files of quotas and orphans, the resize inode's list, and the blocks of the directories on the way.
8. Both marks are right, and nothing but zeros, records and records cut short is between them. A record with a right CRC but an impossible generation, boot, length or reason is refused. A boot's number is never above the generation, and only reasons 3 and 4 have records without text.

It writes single sectors with CMD24, and checks each against the file and p5 at that call. It sends no switch, erase or multiple-block command. After the first failure it writes no more, and the last report on the console names that failure. Finding the file, and each flush, take less than 6 s, against the watchdog's 22 s. A failing kernel stops other cores' writes after the sector under way, waits for that one, and is the last to write.

**A reset waits for the card.** From each CMD24 until the card reports that it is ready again, a write counts as under way, also after a time limit has passed. Before the kernel resets the board it then asks the card for its status (CMD13) until it is ready. It gives up 18 s after the watchdog was last fed, which is before the watchdog would reset, says so on UART2 alone, and resets. The same 18 s bound all that comes before: the wait for another core that has the log, which may have died with it, the last flush, and the reset of the controller's lines. No write starts with less than 2.5 s of them left.

**What a power cut can do.** [DATASHEET] Without `WR_DATA_REL_USR`, bit 0 of `WR_REL_SET` [167], a power cut during a write may also harm data written earlier in the user area. All partitions are in that area, and the distance between p5 and p6 or p7 is no protection, as the card places data as it likes. What does protect them is that no write is under way when the kernel resets the board. Left over are a power cut, a watchdog reset that cuts the card's supply, and a card that is not ready after the wait above, each in the middle of a write. The stock system runs the same risk with each of its own writes. The kernel logs both bytes, and can be built to require the bit (`REQUIRE_WR_REL_USR`). **It is built without for the trials only.** If the first log shows the bit set, require it from then on. The setting is permanent: **never change it**. [UNKNOWN] Its value on this card.

## Boot and the slot A contract

### Environment

| Variable | Value |
|---|---|
| `BOOT_ORDER` | `B` |
| `BOOT_A_LEFT`, `BOOT_B_LEFT` | 3, 3 |
| `kernel_addr_r` | 0x0028_0000 |
| `fdt_addr_r` | 0x0830_0000 |
| `ramdisk_addr_r` | 0x0a20_0000, not used by the slot boot |
| `bootdelay` | 0 |
| `baudrate` | 1500000 |

[VERIFIED-HW] These values were read from the environment stored on the robot. Read them again before each trial.

### What the loader does

[VERIFIED-HW] This is the behaviour written in the stored boot script. Its failure branches have not been exercised.

1. A missing `BOOT_ORDER` becomes `A`. A missing `BOOT_A_LEFT` or `BOOT_B_LEFT` becomes 3.
2. It takes the first slot in `BOOT_ORDER` whose counter is not 0, lowers that counter by 1 and calls `saveenv`. Nothing has been loaded yet. **It does not check whether the save worked**, and boots the slot either way.
3. If it selects no slot, it sets both counters to 3, saves and resets.
4. It finds the partition by GUID among partitions 1 to 12.
5. It loads `/boot/Image` to `kernel_addr_r` and `/boot/microduck.dtb` to `fdt_addr_r` from that ext4 partition. If both load, it clears the stored flag `rauc_nokernel`, and starts the image with `booti` and **no initrd**.
6. It reaches this step if the partition or a file is missing, or if `booti` returns:
   - The order names only this slot: it stops.
   - `rauc_nokernel` is set: it clears the flag, saves and stops.
   - Otherwise it sets this slot's counter to 0, sets the flag, saves and resets.

A missing file in both slots therefore stops the loader. If `booti` returns, the flag has just been cleared, so two images that load but do not start use up both counters. Step 3 then begins the cycle again.

### Consequences for the image

- `/boot/Image` is a flat, uncompressed arm64 Image with a valid header. This is a rule for this board, not a limit of `booti` in general: some U-Boot builds also accept compressed Images. [UNKNOWN] Whether this one does.
- **An initrd must be inside the Image**, as the loader passes none.
- The Image and its zero-filled tail must end below `fdt_addr_r`: at most 0x0808_0000 bytes from the load address.
- [PROVISIONAL] A loader of this age can move the image to the DRAM base plus the header's text offset. Read the running address from the program counter, and choose a text offset that keeps the image clear of the SCMI page and `ramoops`. **VERIFY ON HARDWARE**.
- Use plain files. [VERIFIED-HW] The stock slot uses a symbolic link for each name, so links resolve too.
- `/boot/microduck.dtb` is a copy of the robot's own stock file, made on the robot at installation. It is vendor data and never enters this repository or a release.

### One-shot trial

**Fallback to slot B is conditional.** It needs all of the following: `saveenv` stores the lowered counter, the stored environment stays intact, the loader reads the two-slot order as two slots, slot B still has attempts, and something resets the board.

| Condition | What the next reset does |
|---|---|
| Counter saved as 0, environment intact | Starts slot B |
| Counter save failed | Starts slot A again |
| Environment lost | Starts slot A: the default order is `A` alone, with three attempts, and step 3 then renews them |
| Slot B's counter is also 0 | Step 3 renews both counters, so slot A can start again |
| Hang before the watchdog is armed | No reset. Somebody must cut the power |

[VERIFIED-HW] The stored environment holds `rauc_part` and `rauc_slot`, which the shipped defaults lack and the boot script sets just before it saves. So a save has worked at least once. That does not prove that every save works.

Before the **first write to p5**, and so before the image is installed:

1. **Find the environment.** Read the stock tool's configuration. Record device, offset, size and number of copies, and check that every copy lies wholly outside p5. If the location is not certain, or any copy touches p5, do not install. With a single copy, a power cut during a save can lose the environment.
2. **Have a recovery path that needs neither slot**, and test it: a way to restore the environment and p5 from outside. [UNKNOWN] Which one this loader offers. The recovery key and the debug console are candidates. Without one, do not run the test below and do not arm a trial.
3. **Demonstrate the fallback to slot B**, as follows.

The script loops over `"${BOOT_ORDER}"` in quotes. A shell that keeps `A B` as one word matches neither slot, so step 3 of the loader resets the board for ever, and slot B never starts. [VERIFIED-HW] The live order names one slot, so it does not show which way this loader reads two. The test puts the exhausted slot first. With `B` first, or with an order that was never stored, slot B would start without proving anything.

1. The recovery path is ready and somebody is at the robot. `BOOT_ORDER` is `B`.
2. Set `BOOT_A_LEFT=0` and `BOOT_B_LEFT=3`. Read both back from storage.
3. Set `BOOT_ORDER="A B"`. Read **all three** back from storage. Reset only if they are exactly `A B`, 0 and 3. Otherwise set `BOOT_ORDER` back to `B`, read it back, and stop.
4. Slot B must start. From the stock system, read the environment again: `BOOT_ORDER` is still `A B` and `BOOT_A_LEFT` is still 0. Any other value fails the test, as the loader then took another way to slot B.
5. Set `BOOT_ORDER` back to `B` and read it back.

If the board keeps resetting or slot A starts, the test has failed: use the recovery path, and do not arm a trial.

To arm, with slot B booted and marked good:

| Step | Action | Reason |
|---|---|---|
| 1 | Check that `BOOT_ORDER` is `B` | Slot A cannot start while the counters change |
| 2 | Set `BOOT_A_LEFT=1` | Exactly one attempt |
| 3 | Set `BOOT_B_LEFT=3` | The stock system has all its attempts |
| 4 | Read both back from storage. Stop unless they are 1 and 3 | With the live value of 3, slot A would get three attempts |
| 5 | Set `BOOT_ORDER="A B"` | Slot B must be named, or there is nothing to fall back to |
| 6 | Read all three back from storage. Reset only if they are exactly `A B`, 1 and 3 | **Any mismatch rejects the arming**: do not reset |

After step 5, a stop for any reason, a mismatch in step 6 included, means setting `BOOT_ORDER` back to `B` first and reading it back. If that also fails, do not reset: restore the environment through the recovery path.

Invariants:

1. In a trial, MakepadOS never writes the loader environment and never raises its own counter. The next trial is armed from the stock system. Only [a permanent boot](#permanent-boot) changes `BOOT_A_LEFT`, and nothing else in the environment.
2. MakepadOS writes three things: [the boot log file](#boot-log-file), and in a permanent boot [the image file](#permanent-boot) and the first sector of p2. A trial writes only the log.
3. The rest of p2, p1, p3, p4 and unpartitioned sectors are off limits, because a lost environment starts slot A and not slot B.
4. **A hang is not a reset.** Arm the SoC watchdog as early as possible in the kernel. [TRM] Its longest period is about 89 s, and it cannot be stopped. [UNKNOWN] Whether the loader leaves it running. A hang in the loader or in the first kernel instructions is not covered, so somebody must be at the robot to cut the power.
5. Let the stock system finish booting and mark itself good between trials. Check after each one that `BOOT_A_LEFT` is 0. If it is not, the save failed: set `BOOT_ORDER` to `B` and stop.

[VERIFIED-HW] On the inspected robot the stock system runs from slot B, marked good. Slot A is inactive and marked bad. [UNKNOWN] What slot A contains. Save an image of p5 before the first write.

[PROVISIONAL] A stock system update writes the inactive slot, and so replaces MakepadOS in slot A. That is harmless, but expect it.

### Permanent boot

This is a contract of ours, and no stock feature. MakepadOS stays on the robot if slot A has these files. The stock system makes them, as it does the boot log file. Without the first one a boot is a [one-shot trial](#one-shot-trial), and changes nothing in p2.

| File in slot A | Content |
|---|---|
| `/boot/makepados.mode` | `permanent`, with or without white space around it |
| `/boot/ota.key` | 32 random bytes, made for this robot: the HMAC-SHA256 key of remote control. It never enters this repository, a log or a release |
| `/boot/Image-makepados` | The image, in a file of exactly 4 MiB (8192 sectors) in one written extent, zeros behind the image. `/boot/Image` is a symbolic link to it |
| `/boot/wifi.pmk` | The networks to join |

**The counter.** `BOOT_A_LEFT` is the only thing in p2 that MakepadOS changes, and only between 0 and 1. The loader has lowered it to 0 before it starts slot A, so until MakepadOS sets it to 1 every reset leads to slot B. All of this must hold for a write, or nothing is written:

1. Every partition table check passes. The second partition is the one named `uboot_env`, at LBA 8128 to 8191, and no other has that name.
2. The environment's CRC is right. `BOOT_ORDER` names both `A` and `B`, `BOOT_B_LEFT` is at least 1 and `BOOT_A_LEFT` is 0 or 1.
3. Both values, and the CRC that goes with them, differ in the first sector only.

The write is one CMD24 to LBA 8128, and the card then has to report that it is ready. All 64 sectors are read back and compared, and the CRC, the value and slot B's attempts are checked again. An environment that has the value already is not written. [PROVISIONAL] One sector is stored whole or not at all. The card promises that only with `WR_DATA_REL_USR` set, [which is not known here](#boot-log-file). A power cut in that one write can therefore cost the environment, and then the loader starts slot A with its defaults.

**Confirmation.** A boot that is to stay has 90 s to show that it works: it is on the Wi-Fi network, has an address, has its key, and has found the environment and the image file in order. Only then does it set `BOOT_A_LEFT` to 1. Once that has been read back, it lifts the deadline. Otherwise the deadline resets the board into slot B. The SoC watchdog, 22 s, runs all the time. What the confirmation does not cover: an image that confirms itself and fails later starts again in slot A. The face button, held from the start of that boot, still leads to slot B, as the counter is 0 then.

**The way back.** The face button held for 3 s resets into slot B. Early in a boot the counter is 0 and a reset is enough. After the confirmation MakepadOS first sets it to 0, tries up to three times, and then resets. The same can be asked for over the network.

**A new image** replaces the old one in its own file. No inode, bitmap, directory or journal of the file system is written. The order is:

1. Check the whole image in memory: its header, its size of at most 4 MiB and its SHA-256.
2. Find the environment and the image file. The file has to pass the same checks as the boot log file, points 4 to 7, without the marks.
3. Set `BOOT_A_LEFT` to 0. From here on a power cut leads to slot B.
4. Write all 8192 sectors, the image and then zeros, one sector at a time.
5. Read all of them back. They must be the same, and the image's SHA-256 must be right.
6. Set `BOOT_A_LEFT` to 1 and reset. The new image has one attempt and must confirm itself.

A failure in step 4 or 5 leaves the counter at 0. The next boot is then the stock system's, which can write the file again. If step 6 fails, the new image is whole but may have no attempt.

**On the network** MakepadOS answers on two UDP ports: 7788 is the DuckLink of the robot's runtime, and 7789 is control and new images. Every request on 7789 but a greeting, which only reads, carries the nonce of this boot and an HMAC-SHA256 under the robot's key. Without a key it answers only the greeting.

## Serial ports

**The alias numbers are not the UART numbers.** UART2 and UART3 are swapped. Always select a port by its address.

| UART | Base | SPI | Alias, stock name | Pads | Use |
|---|---|---|---|---|---|
| UART1_M0 | 0xfe650000 | 117 | `serial1`, `ttyS1` | RX GPIO2_B3, TX GPIO2_B4, RTS GPIO2_B5, CTS GPIO2_B6, f2 | Bluetooth. [VERIFIED-HW] HCI H4, 1.5 Mbaud |
| UART2_M0 | 0xfe660000 | 118 | **`serial3`** | RX GPIO0_D0, TX GPIO0_D1, f1 | **Debug console**, 1.5 Mbaud 8N1 |
| UART3_M1 | 0xfe670000 | 119 | **`serial2`, `ttyS2`** | RX GPIO3_C0, TX GPIO3_B7, f4 | **Servo bus** |

A console opened through `serial2` would print into the servo bus.

[DATASHEET] The tree lists pads without a signal name. The RX, TX, SCL, SDA and SPI signal names in this file are those of the pin definitions in the RK3566 datasheet V1.4, section 2.8.

[TRM] Group select, SYS_GRF+0x30c: UART1 bit 8 = 0, UART2 bits [11:10] = 0, UART3 bit 12 = **1**.

### Console

- The UART2 node is **`disabled`**. A separate `fiq-debugger` node owns the port: serial id 3, 1,500,000 baud, SPI 252. A driver that searches for an enabled UART node misses the console.
- The boot arguments name it for early output: `earlycon=uart8250,mmio32,0xfe660000`.
- Keep the loader's divisor.

### Servo bus

[VERIFIED-HW] The stock configuration states that fifteen servos and one `imu_to_dxl` board, sixteen devices in all, share UART3. It names the servos as XL330. [DATASHEET] They speak DYNAMIXEL Protocol 2.0.

- [VERIFIED-HW] The stock system has the port set to **1,000,000 baud, 8N1**, with RTS/CTS flow control off (`-crtscts`). The capture does not include the software flow-control flags. [UNKNOWN] Signal levels and timing on the wire.
- [VERIFIED-HW] The stock control loop runs at 50 Hz and its configuration uses Fast Sync Read (0x8a) by default: all sixteen devices answer in one status packet, so the bus turns around once.
- [VERIFIED-HW] The stock system itself loses some of these reads, to timeouts and to parsing errors: from none to 82 in five minutes. One lost read must not stop the loop. Count them.
- [VERIFIED-HW] The stock configuration states that Fast Sync Read needs XL330 firmware 46 or later, and support in the `imu_to_dxl` board. A device without it does not answer, and the whole read fails. Offer Sync Read (0x82) as a setting.
- [DATASHEET] The joined reply has ID 0xfe and instruction 0x55. For each device it then holds error (1), ID (1), data (n) and CRC (2). Length is 1 + devices x (n + 4).
- [DATASHEET] **The joined reply is not byte-stuffed.** This is an exception to the rule for ordinary status packets: do not remove an `FD` after `FF FF FD`. Take Length and the block positions from the request, not from a search for a header.
- [PROVISIONAL] Each device returns 12 bytes. For a servo that fits addresses 124 to 135: PWM, current, velocity and position. For sixteen devices Length is then 257 and the packet is 264 bytes: 2.64 ms at 1 Mbaud. A valid CRC confirms the size, not what the bytes mean. Compare the values with single Reads.
- [VERIFIED-HW] The servo IDs are 10 to 14, 20 to 24 and 30 to 34. In the twenty-first trial boot all fifteen answered a Ping from MakepadOS with model 1200, an XL330-M288-T, and firmware 4. That is below the 46 of the line above, so read them with Sync Read: in the twenty-second boot 15 bytes from each of the fifteen took 4570 us in all.
- [VERIFIED-HW] One other device answers a Ping, at ID 200, with a servo's model number, 1200, and firmware 7. [PROVISIONAL] It is `imu_to_dxl`, as the stock configuration names no seventeenth device.
- [VERIFIED-HW] In the twenty-third boot ID 200 answered together with the fifteen servos in one Sync Read of 12 bytes at address 126: sixteen of sixteen in 4553 us. By itself it answers Reads of addresses 0 to 143. From 144 on, and for a Read that goes past 143, it returns a range error. Addresses 0 to 15 hold `b0 04 00 00 00 00 07 c8 03` and zeros: model 1200, firmware 7 and ID 200, as in a servo's table. 16 to 123 are zero.
- **Body IMU sample**, addresses 124 to 143, ten words of 16 bits, low byte first. [VERIFIED-HW] The bytes, and which of them change. [PROVISIONAL] What they mean:

  | Address | Field | Seen with the robot at rest | Meaning |
  |---|---|---|---|
  | 124 to 129 | gyro x, y, z, signed | -21, 21, 7 | [VERIFIED-HW] 17.5 mdps per count |
  | 130 to 135 | quaternion x, y, z | 0xb691, 0x3906, 0xb92a | [VERIFIED-HW] IEEE half-precision numbers, not fractions of 2^15. w = sqrt(1 - x^2 - y^2 - z^2), not sent |
  | 136 to 141 | acceleration x, y, z, signed | 2848, -7532, -1022 | Units of 1/8192 g, so a range of 4 g either way |
  | 142 to 143 | sample counter, unsigned | 959, then 967 | 8 more after at least 50 ms: at most 160 samples a second |

  The twenty-third and twenty-fourth boots settled the quaternion and the gyroscope's scale. [The peripheral specification](microduck-peripherals.md) has the evidence. The acceleration is 0.991 g long. [PROVISIONAL] The axes and signs: turning the robot by hand has to confirm them.
- [VERIFIED-HW] All fifteen servos have the alert bit, 0x80, set in their status, and the Hardware Error Status of servo 10 is 0x01. [DATASHEET] That is the input voltage error. [VERIFIED-HW] Servo 10 is set to 7.0 V at most and 3.5 V at least, while the servos measured 7.4 to 7.6 V: the supply is above the limit. Its PWM limit and its goal PWM are 885. Its Shutdown, address 63, is 0x34. [DATASHEET] Bit 0 of that is the input voltage error, and it is clear, so this error does not turn torque off. The factory value is 0x35.
- [VERIFIED-HW] **Servo 10 had torque on**, address 64 = 1, when MakepadOS read it in the twenty-third boot. MakepadOS had written nothing to the bus, so torque outlives a reset of the SoC. Do not take torque off for granted after a boot: read address 64 of each servo.
- [VERIFIED-HW] The settings of all fifteen servos, read by MakepadOS: Return Delay Time 0, Drive Mode 0, Operating Mode 3, position limits 0 to 4095, Startup Configuration 0, Shutdown 0x34. The Homing Offset is -512 on the knees, 13 and 23, and 0 on the others. In the order yaw, roll and pitch of the hip, knee, ankle the left leg has the IDs 20 to 24 and the right leg 10 to 14. Neck pitch is 30, then pitch 31, yaw 32 and roll 33 of the head, and the beak is 34.
- [VERIFIED-HW] Transmitted bytes do not come back on RX: after the first Ping came the servo's status alone. The board turns the wire around by itself, as the port only sent and received. [UNKNOWN] How. The UART node names no direction pin.
- **Send nothing that writes until the `imu_to_dxl` layout is known.** Until then only three packets may leave: a Ping to one ID, a Read from one ID, and a Sync Read (0x82) that lists none but the fifteen servos and ID 200. None of them changes a register. Any other device that answers gets a Ping only. A driver that fights the wire's turnaround can still disturb any device on it, so the line has to be idle first: for 1 ms RX is high and the port receives nothing, not even a damaged byte. A byte that came in that time means that somebody else is talking: send nothing, and do not drop it in silence. The first Ping also shows whether the transmitted bytes come back.
- 1 Mbaud needs [the USB PHY's PLL or the GPLL](rk3566-soc-io-map.md#uart). Prove the clock in the UART's own loopback, modem control bit 4, before a pad is connected. Send 48 bytes, which the FIFO of 64 takes at once, and time from the first byte's arrival to the last one's. The time from the first write also holds what the port needs to start.
- **Judge that span against the crystal's, not against 10 bits a byte.** [The port pauses between two bytes](rk3566-soc-io-map.md#uart). First take the spans at 1.5 Mbaud with a divisor of 1, and at 750 kbaud with a divisor of 2. At 1 Mbaud the span is then 3/2 of the first, or 3/4 of the second, by the divisor in use. Allow 3%.
- An interrupt that holds the last byte back makes a faster clock look right. So take two good rounds, and count none with more than 25 us between two arrivals, or 30 us at 750 kbaud.
- [VERIFIED-HW] In the twentieth trial boot all three clocks from the GPLL gave 48 right and even bytes at 1 Mbaud, and the USB PHY's PLL / 30 only 8 of them. Nothing was sent to the servos, because the check still expected 10 bits a byte. The check tries the USB PHY's PLL / 30, the GPLL / 37, the GPLL / 74 and the GPLL / 3 x 4 / 99, in this order.
- [VERIFIED-HW] In the twenty-first the crystal took 353 us with a divisor of 1 and 693 us with a divisor of 2. The USB PHY's PLL failed again, and the GPLL / 37 passed with 518 us. The line was idle, and every servo answered. The servo loops therefore open the port on the GPLL / 37.
- If a pad of the port is connected already, send nothing at all. Afterwards, give the pads, the clock and its gates back as they were, and reset the port.
- Before that, the boot log records the port's clocks, reset, pins, pad levels, line control and status, all by reads. It reads the last two only while the port runs from the crystal with its gates open.

[VERIFIED-HW] How the loader left the port, read by MakepadOS in its seventh trial boot:

| Item | Value |
|---|---|
| Clock gates, reset | Open, released |
| Clock select, CRU+0x1e0 | 0x200b: the 24 MHz crystal. The divider field is not in use |
| USB PHY's reference and register clocks | On. This does not show whether its PLL runs |
| Pads routed to UART3 | No |
| Pad levels | TX GPIO3_B7 high, RX GPIO3_C0 low. One sample |
| Line control, UART status | 0x0, 0x6: never set up, transmit FIFO empty, not busy |

An idle UART line is high. [VERIFIED-HW] RX is low only until the pads are routed to the port: 100 us later it was high, and stayed so for 1 ms.

[VERIFIED-HW] The stock state report has 15 joints after the trunk, in this order:

| Index | Group |
|---|---|
| 0 - 4 | Left leg, 5 |
| 5 - 9 | Neck, head and mouth, 5 |
| 10 - 14 | Right leg, 5 |

This is the order of the report. It is **not** evidence for servo IDs or bus order, and it differs from an order that puts both legs first. Map joints by name.

[PROVISIONAL] Order inside a leg: hip yaw, hip roll, hip pitch, knee, ankle. Inside the middle group: neck pitch, head pitch, head yaw, head roll, mouth. Confirm each by moving one joint by hand with torque off.

The control-table, watchdog and safe-start rules of [the peripheral specification](microduck-peripherals.md#safe-start-and-stop) apply, with the changes below. The 14-servo timing there does not.

**Broadcast writes reach the IMU board too.** The emergency stop in that specification is a broadcast Write of 0 to address 64. Here `imu_to_dxl` also receives it, and what its address 64 does is [UNKNOWN]. Until the board's register map is known, or the write is shown to be harmless on a bench setup:

- Send no plain broadcast Write, Reg Write, Action, Reboot or Factory Reset on this bus.
- Send no Sync Write either, for goals or for a stop, until `imu_to_dxl` is shown to ignore one that does not list it. [DATASHEET] The packet goes to ID 0xfe and only the listed devices should act on it, but that this custom board follows the rule is [UNKNOWN].
- Until then, stop with an **individually addressed Write** of 0 to address 64 of each servo that may have torque. Check each status reply, then read address 64 back.
- After that check, the stop may be one Sync Write of 0 to address 64 that lists the fifteen servo IDs. Send it more than once, as it has no reply, then read address 64 of each servo.

**A goal write can turn torque on.** [DATASHEET] If bit 3 of Drive Mode, address 10, is set, writing a goal enables torque. With torque off, read Drive Mode of each servo and check that bit 3 is clear **before preparing any goal**. If it is set or cannot be read, write no goal to that servo.

**The Bus Watchdog cannot be tested with torque off.** [DATASHEET] It only runs while torque is on. Test it on one mechanically restrained servo at a low limit, after all torque-off checks. Any instruction packet may feed it, so stop all traffic on the bus for the test.

## eMMC

| Item | Value |
|---|---|
| Controller | Synopsys DWC MSHC, SDHCI register model, `rockchip,rk3568-dwcmshc` |
| Base, size, interrupt | 0xfe310000, 0x10000, SPI 19 |
| Bus | 8 bits, fixed device |
| Clocks | Core up to 200 MHz, block 200 MHz, timer 24 MHz |
| Alias | `mmc0` |
| microSD, SDMMC0 0xfe2b0000 | `disabled`, alias `mmc1` |

- 200 MHz is a ceiling, not a mode. The tree names no HS200 or HS400 capability. [VERIFIED-HW] The stock system reports HS200. [UNKNOWN] The delay-line settings. Start at 400 kHz, then use a mode that needs no tuning.
- **Writes are bounded by what was checked.** The lowest write call takes one sector, and only from the boot log file, the image file or the first sector of p2, each found after all [partition table checks](#partition-table-checks) have passed. Any doubt means read-only.
- A driver that writes more than one sector at a time does its bounds check at that call, with checked arithmetic on first and last sector. A request that starts inside p5 and ends outside it is refused whole, not shortened. Erase, discard and secure trim follow the same rule, and are refused if the erase unit would reach outside p5. No raw-disk write path may exist.
- [DATASHEET] Never issue a switch command that changes the boot partition, the write protection or the enhanced area. Some of those are permanent.

## USB-C

| Item | Value |
|---|---|
| Controller | DWC3 at 0xfcc00000, size 0x400000, SPI 169, `dr_mode = "otg"` |
| PHY | USB 2.0 PHY at 0xfe8a0000, SPI 135, OTG port enabled, host port disabled |
| Speed | High speed at most. UTMI interface, 16-bit (`utmi_wide`) |
| Power domain | PD_PIPE |
| Host DWC3, 0xfd000000 | `disabled`. Uses the host port of the same USB 2.0 PHY at 0xfe8a0000, and the PIPE PHY at 0xfe830000 |
| EHCI 0xfd800000 and 0xfd880000, OHCI 0xfd840000 and 0xfd8c0000 | `disabled`. Use the second USB 2.0 PHY at 0xfe8b0000, also `disabled` |

- [VERIFIED-HW] The stock system runs a gadget on this port, with a serial function and a network function. The network link was down when it was inspected.
- This is the first network path for MakepadOS: gadget networking and Desk Link need no wireless firmware.
- Program the port as USB 2.0 only, as the RK3566 map describes. Turn LPM and automatic U1 and U2 entry off for first bring-up.
- Run as a device only. Never drive VBUS. [UNKNOWN] Whether the port can supply it.
- The tree enables no second USB port, so a USB Wi-Fi adapter would take this one.

## Wireless

[VERIFIED-HW] The stock system starts Bluetooth with a service for a WQ9201S, over HCI H4 at 1.5 Mbaud. The tree does not name the chip. **VERIFY ON HARDWARE** from its SDIO ID. Its driver is deferred, and it needs vendor firmware, which this repository does not ship.

| Function | Pads |
|---|---|
| SDIO, SDMMC1 0xfe2c0000, SPI 99, 4 bits | Data GPIO2_A3 to A6, command GPIO2_A7, clock GPIO2_B0, f1 |
| Wi-Fi power enable | GPIO2_C0, high enables. The tree waits 200 ms after power-on |
| Wi-Fi wakes host | GPIO2_B7, input |
| Bluetooth reset | GPIO2_C1 |
| Host wakes Bluetooth / Bluetooth wakes host | GPIO2_B1 / GPIO2_B2 |

These pads differ from the ZERO 3W, where the control nets go to GPIO0. Leave Wi-Fi power as the loader set it until a driver exists.

## SPI

| Bus | Base | SPI | Pads | Select | Clock limit | Device |
|---|---|---|---|---|---|---|
| SPI3_M0 | 0xfe640000 | 106 | Clock GPIO4_B3, MISO GPIO4_B0, MOSI GPIO4_B2, f4 | GPIO4_A6, f4, controller CS0 | 8 MHz | [UNKNOWN]. Generic `rockchip,spidev` |
| SPI1_M1 | 0xfe620000 | 104 | Clock GPIO3_C3, MISO GPIO3_C2, MOSI GPIO3_C1, f3 | GPIO3_A1, GPIO, active low | 5 MHz | Generic `rockchip,spidev`. [VERIFIED-HW] Belongs to the stock NFC service |

[TRM] SPI3 group select: SYS_GRF+0x30c bit 6 = 0.

**SPI3.** [UNKNOWN] What is attached, or whether anything is. The tree describes an endpoint and not a part. The head IMU is **not** proven to be here: the stock system finds it [on I2C3](#head-imu). Send nothing on SPI3 until a schematic or a trace of the stock system names the device.

**NFC, SPI1.** Interrupt GPIO3_C4, rising edge. Reset GPIO3_C5, active high. [UNKNOWN] The part number and SPI mode: the tree names only a generic device.

## I2C

| Bus | Base | SPI | Pads: SCL, SDA | Address | Device |
|---|---|---|---|---|---|
| I2C0 | 0xfdd40000 | 46 | GPIO0_B1, GPIO0_B2, f1 | 0x20 | RK809 PMIC and codec. Interrupt GPIO0_A3, active low |
| | | | | 0x41 | SYR827 buck converter, CPU supply |
| I2C1 | 0xfe5a0000 | 47 | GPIO0_B3, GPIO0_B4, f1 | 0x50 | 24C32 EEPROM, 32-byte pages, marked read-only |
| I2C2_M1 | 0xfe5b0000 | 48 | GPIO4_B5, GPIO4_B4, f1 | 0x37 | GC2093 camera |
| I2C3_M1 | 0xfe5c0000 | 49 | GPIO3_B5, GPIO3_B6, f4 | 0x20 | [VERIFIED-HW] AW21009G face LEDs: register 0x70 reads 0x12 |
| | | | | 0x45 | AW2023 RGB LED |
| | | | | 0x6a | [VERIFIED-HW] LSM6DSV16X head IMU. Not in the tree |
| | | | | 0x29 | [VERIFIED-HW] No acknowledge on a plain read. [PROVISIONAL] The address of an optional VL53L8CX depth sensor. Not in the tree |

[VERIFIED-HW] In its tenth trial boot MakepadOS read the ID at 0x20, and a plain read of one byte at 0x29 got no acknowledge. The eleventh and twelfth gave the same. That does not prove that no sensor is fitted: one without power or held in reset would not answer either. The stock kernel lists all of these devices except the depth sensor and the head IMU. Its robot service reads the IMU directly through the bus device, so no kernel driver is bound to 0x6a.

- [TRM] I2C3 group select: SYS_GRF+0x304 bit 0 = 1. The field for I2C2 is not in the RK3566 map. Take it from the TRM.
- **I2C0 is read-only for first bring-up.** It holds the CPU, logic and DRAM supplies. The CPU rail's range is 0.7125 to 1.390 V, 1.0 V at start. The codec shares address 0x20 with the regulators, so a codec driver needs a list of the registers it may write.
- **The EEPROM is read-only.** Its content identifies one robot. Never log it.
- Address 0x20 is both the PMIC on I2C0 and the LED driver on I2C3. A driver must carry the bus with the address.

### Head IMU

[VERIFIED-HW] At start the stock system reports an LSM6DSV16X on **I2C3 at 0x6a**, with orientation fused on the chip, at 60 Hz. Its configuration states that 60 samples a second take 15 burst reads.

1. Before any write, read WHO_AM_I, register 0x0f. [DATASHEET] It must return **0x70**. On any other value or a NACK, write nothing to the address and report no head IMU.
2. Then follow [the peripheral specification](microduck-peripherals.md#lsm6dsv16x-over-i2c). Take orientation from the on-chip fusion through the FIFO, at 60 Hz.
3. The tree gives no interrupt pin, so poll the FIFO level.
4. The LED drivers are on the same bus. One owner must serialise the heartbeat, the face LEDs and the IMU bursts.

[VERIFIED-HW] MakepadOS read it in its sixth trial boot, with the robot at rest:

| Item | Value |
|---|---|
| WHO_AM_I at 0x6a | 0x70 |
| Acceleration | -0.493, 0.090, 0.868 g. Its magnitude is 1.002 g |
| Angular rate | -0.005, 0.002, -0.004 rad/s |
| Temperature | 46.6 °C, logged without a check of its new data flag |

[VERIFIED-HW] The seventh trial boot read -0.498, 0.098, 0.864 g, 1.002 g in total, and **46.9 °C with the new data flag set**.

The axes are the chip's own. [UNKNOWN] How the chip is turned in the head.

This is the head's IMU. [VERIFIED-HW] The body's IMU is behind `imu_to_dxl` on the servo bus. Balance uses the body's.

### AW2023: boot heartbeat

[DATASHEET] From the manufacturer's datasheet, except the output colours, which are the tree's labels. 8-bit registers, up to 400 kHz. All reset to 0 except the ID and the power-up flag in 0x02.

| Address | Register | Fields |
|---|---|---|
| 0x00 | ID and reset | Reads 0x09. Write 0x55 to reset the part |
| 0x01 | Global control | Bit 0 enables the chip. Bits 7 to 5, 3 and 2 enable interrupts. Bits 4 and 1 are reserved: write 0 |
| 0x02 | Status, cleared by reading | Power-up 4, undervoltage 3, over-temperature 2 |
| 0x04 | Protection and maximum current | [1:0]: 0 15 mA, 1 30 mA, 2 5 mA, 3 10 mA |
| 0x30 | Output control | Enables for LED0 to LED2 in bits 0 to 2 |
| 0x31 / 0x32 / 0x33 | Configuration of LED0 / 1 / 2 | [3:0] current in fifteenths of the maximum; 4 pattern mode; 5 fade in; 6 fade out |
| 0x34 / 0x35 / 0x36 | Brightness of LED0 / 1 / 2 | 0 to 255 |

| Output | Colour |
|---|---|
| LED0 | Blue |
| **LED1** | **Green** |
| LED2 | Red |

In standby only registers 0x00 and 0x01 accept writes, so enable the chip before the rest. An undervoltage or over-temperature event clears the enable bit.

Green at 5 mA:

1. Connect I2C3_M1 and turn on its clocks.
2. Read 0x00. Continue only if it is 0x09.
3. Write 0x55 to 0x00. This transfer must complete with every byte acknowledged: if it fails, the reset was not delivered, so stop.
4. Wait 1 ms, then read 0x00 until it returns 0x09, with a bound on the retries. The part may not answer while it recovers from the reset, so a NACK is allowed in these reads and nowhere else. If the retries run out, stop.
5. Read 0x01. Continue only if it is 0. This does not prove a reset, as the register is also 0 in standby, and the ID is a constant. The evidence for the reset is the acknowledged write in step 3.
6. 0x01 = 0x01: enable.
7. 0x04 = 0x02: 5 mA maximum.
8. 0x32 = 0x0f: LED1 at the full 5 mA, manual mode.
9. 0x35 = 0xff: full brightness.
10. 0x30 = 0x02: LED1 on, the others off.

**If any transfer fails, other than a NACK allowed in step 4, stop there**, leave the LED alone for this boot, and let the kernel continue. The outputs are enabled last for this reason: if the write to 0x04 were lost and the rest went on, the LED would run at the reset maximum of 15 mA.

Toggle 0x35 between 0xff and 0x00 from the kernel's timer. **Do not use the chip's pattern mode as a heartbeat**: it keeps blinking after the kernel has died. A failed LED write must never stop the boot.

The interrupt output is on GPIO4_C7, active low with a pull-up. The heartbeat does not need it.

### AW21009: face LEDs

| Channel | Label | Channel | Label | Channel | Label |
|---|---|---|---|---|---|
| 1 | gr1 red | 4 | green1 green | 7 | gr2 green, stock heartbeat |
| 2 | gr1 green | 5 | gb green | 8 | gr2 red |
| 3 | green2 green | 6 | gb blue | 9 | Camera, red |

Channel n is the tree's `reg` value, 1 to 9. [VERIFIED-HW] The chip is the G variant, by its ID of 0x12. [DATASHEET] Bit 0 of register 0x20 enables it, the outputs need about 200 us after that, and a write of 0 to register 0x45 applies new brightness and current values. Channel 9 should be lit whenever the camera streams.

[DATASHEET] Registers of the G variant, all 0 after a reset except the ID:

| Address | Register |
|---|---|
| 0x20 | Control: enable 0, brightness resolution [2:1] (0 is 8 bits), clock [6:4], power save 7 |
| 0x1f + 2n | Brightness of channel n, low byte. The next register holds its high bits |
| 0x45 | Update |
| 0x45 + n | Current share of channel n |
| 0x58 | Global current share |
| 0x70 | Reads the ID, 0x12. A write of 0 resets the chip, which then takes no command for 2 ms |

The current is the maximum times both shares and the brightness, each in 256ths. The maximum is 40 mA with 4 kohm at ISET. [UNKNOWN] The resistor on this board: keep the global share low until it is known. At a global share of 0x20, 4 kohm would mean 5 mA at most, and brightness 0x40 a quarter of that.

**Turn the LEDs off before a reset of the SoC.** Nothing in the tree ties the chip to the SoC's reset, so it would go on showing its last values [PROVISIONAL].

The chip also answers at the broadcast address 0x1c. Read the ID first, and write nothing to another chip.

## Camera

| Item | Value |
|---|---|
| Sensor | GC2093 at I2C2 0x37, MIPI CSI-2, data lanes 1 and 2 |
| Sensor clock | GPIO4_C0, f1, from the CRU |
| Power down / reset | GPIO3_C6, active high / GPIO4_C1, active low |
| Supplies | 2.8 V analog and 1.2 V core, both always on; 1.8 V I/O from the PMIC |
| PHY | CSI2 DPHY hardware at 0xfe870000. Logical `csi2-dphy0` is enabled, 1 and 2 are disabled |
| CSI-2 host | 0xfdfb0000, SPI 8 and 9 |
| Capture, RKCIF | 0xfdfe0000, size 0x8000, SPI 146. Its IOMMU is at 0xfdfe0800 on the same interrupt |
| ISP | 0xfdff0000, SPI 57, 58 and 60 |
| Power domain | PD_VI |

- The stock tree sends the PHY to the **ISP**. The CSI-2 host's logical node and all RKCIF channels are `disabled`. Raw capture through RKCIF is therefore a new path that the stock system does not demonstrate.
- RKCIF and its IOMMU share one interrupt. A handler must check both.
- [UNKNOWN] Sensor clock rate, lane rate, sensor register sequence and mounting rotation. A vendor register sequence must not be copied. Use the manufacturer's datasheet.

## Audio

| Path | Controller | Pads | Notes |
|---|---|---|---|
| Speaker | I2S1_M0, 0xfe410000, SPI 53, DMAC1 lines 2 (TX) and 3 (RX) | MCLK GPIO1_A2, SCLK GPIO1_A3, LRCK GPIO1_A5, SDO0 GPIO1_A7, SDI0 GPIO1_B3, f1 | RK809 DAC, then an amplifier. [VERIFIED-HW] The stock configuration calls it an NS4150B |
| Microphone | PDM_M0, 0xfe440000, SPI 76, DMAC1 line 9 (RX) | CLK1 GPIO1_A4, SDI1 GPIO1_B2, f3 | `facemic`, two channels |

- MCLK is 12.288 MHz and 256 times the sample rate, which gives 48 kHz. Both directions take their clocks from the transmitter.
- The PDM input map is 1, 0, 2, 3: the microphone's data line SDI1 is the first path.
- [VERIFIED-HW] The stock configuration states that the amplifier takes its input from the codec's **left headphone output**. Registers, clocks and the datasheet's headphone sequence are in [the audio specification](rk3566-audio.md). [VERIFIED-HW] That sequence plays on this board.
- GPIO1_B0 is an amplifier control pad, set as a GPIO with a pull-down. [VERIFIED-HW] Active high, by [the chime of the twentieth trial boot](rk3566-audio.md#bring-up-order), and again in the twenty-fifth (`amp_active_high=true`). Start with the DAC muted and a low level.
- [VERIFIED-HW] The stock system uses +9 dB on the headphone stage. Do not start there: the speaker's limit is not known.

## Button, fan and temperature

| Item | Value |
|---|---|
| Face button | GPIO4_D0, active low, no internal pull. Behind a pinhole. Held for 3 s it asks for [the stock system](#permanent-boot) |
| Recovery key | SARADC 0xfe720000, SPI 93, channel 0. Pressed near 0 V, released at 1.8 V |
| Fan | PWM8_M0: channel 0 of the block at 0xfe6f0000, GPIO3_B1, f5, period 40 us (25 kHz) |
| Fan speed | GPIO3_B0, falling edge, pull-up, 2 pulses per turn |
| TSADC | 0xfe710000, SPI 115. Sensor 0 SoC, sensor 1 GPU |

| Stock threshold | Value |
|---|---|
| Fan low / middle / high | 60 / 68 / 75 °C, at duty 110 / 180 / 255 of 255 |
| Throttling | 85 °C |
| Critical shutdown | 115 °C |
| Hardware reset by the TSADC | 120 °C |

Run the fan at a fixed middle duty until the TSADC driver is verified. If a temperature read fails, or from 75 °C on at either sensor, use full duty.

## Bring-up checklist

A milestone starts only after the one before it has passed. Every trial uses the one-shot contract above.

### OS-A1: boot and heartbeat

- [ ] On the stock system: slot B booted and marked good; environment read and recorded privately; image of p5 saved.
- [ ] **Before anything is written to p5:** the environment's device, offset, size and copies are known, and every copy lies wholly outside p5.
- [ ] Before anything is written to p5: the recovery path has been tested. The loader has then started slot B from a stored and read-back `BOOT_ORDER="A B"`, `BOOT_A_LEFT=0`, `BOOT_B_LEFT=3`, and `BOOT_ORDER` is back at `B`.
- [ ] Every [partition table check](#partition-table-checks) passes on the robot. Only then is the image written to p5, read back and compared.
- [ ] The trial is armed in the order given above: both counters read back as 1 and 3 before `BOOT_ORDER` changes, and all three variables read back as `A B`, 1 and 3 before the reset. Any mismatch rejects the arming.
- [ ] The Image has a valid header, holds its initrd and ends below 0x0830_0000 when loaded.
- [ ] The board matches the first compatible string. Page 0 is not reserved by the empty nodes. The SCMI page and `ramoops` are.
- [ ] The kernel stops with a message if the loader's tree has no memory bank.
- [ ] The console prints on UART2, found by address. Nothing of it is sent on UART3.
- [ ] Somebody is at the robot to cut the power, for a hang before the watchdog is armed.
- [ ] The watchdog is armed. A deliberate hang after that point returns to slot B without a power cycle.
- [ ] The AW2023 returns 0x09, and green blinks from the kernel's timer. With a failed transfer simulated, the LED stays off and the boot continues.
- [ ] The next reset starts slot B, with `BOOT_A_LEFT` at 0 and `BOOT_ORDER` unchanged.
- [ ] The MakepadOS image contains no storage write path but the one to the boot log file. Before and after the trial, from the stock system, compare hashes of: both GPT copies, all unpartitioned sectors, p1 to p4, p5, p6 (the stock system mounts it read-only), boot0 and boot1.
- [ ] The hashes are recorded as proof of unchanged contents only. They cannot show that no write command was sent, for example one that stored the same data.
- [ ] The only accepted differences are the sectors of the boot log file, and inside the known environment area the variables that the loader and the stock system change. p7 changes whenever the stock system runs, so check its file system and compare the calibration files instead.

### OS-A2: USB-C gadget

- [ ] PD_PIPE is on and the DWC3 ID reads as expected before any write.
- [ ] A host enumerates the gadget at high speed, with the plug either way round.
- [ ] Networking and Desk Link survive ten unplug and replug cycles.
- [ ] VBUS is never driven.

### OS-A3: servo bus, IMUs and policy

Torque off, for the whole group:

- [ ] The robot hangs or lies in a safe stand.
- [ ] The baud rate of 1,000,000 is confirmed. Sixteen IDs and the firmware versions are found with Ping and Read only.
- [ ] Fast Sync Read returns all sixteen devices. The result equals Sync Read.
- [ ] Each joint's index, sign and limits are confirmed by hand.
- [ ] The head IMU on I2C3 at 0x6a returns 0x70 before anything is written to it. Nothing is sent on SPI3.
- [ ] Signs of both IMUs are checked by tilting.
- [ ] Drive Mode bit 3 reads clear on every servo, before any goal is prepared.
- [ ] The 50 Hz loop runs for ten minutes with no missed deadline, with the 61-input policies evaluated. Lost reads are counted and handled.

One servo with torque, mechanically restrained, at a low current or PWM limit, all others off:

- [ ] Its Drive Mode bit 3 is read again and is clear, before its goal is prepared.
- [ ] The emergency stop, as a Write of 0 to address 64 addressed to this servo alone, turns torque off, and address 64 reads back 0. No Sync Write is sent in this group.
- [ ] The emergency-stop test left torque off, and the Bus Watchdog only runs with torque on. So the whole [safe-start sequence](microduck-peripherals.md#safe-start-and-stop) is repeated on this servo alone, with addressed packets only: Drive Mode bit 3 is read again and is clear, the goal, low limit and Bus Watchdog are set, torque is enabled, and address 64 reads back 1.
- [ ] Only then is the Bus Watchdog tested: it trips after all bus traffic stops. Whether the servo then holds or goes limp is recorded.

Whole robot:

- [ ] Plain broadcast writes are shown to be safe for `imu_to_dxl`, or the code contains none. With torque off everywhere, `imu_to_dxl` is shown to ignore a Sync Write that does not list it. Until then the code sends none.
- [ ] The emergency stop works on all fifteen servos: a Sync Write to the listed IDs if that check passed, otherwise one addressed Write per servo.
- [ ] Only then is torque enabled on all servos, at a low limit, with the robot supported and the Bus Watchdog set.

### OS-A4: storage, audio and camera

- [ ] The eMMC identifies, and every [partition table check](#partition-table-checks) passes.
- [ ] Tests with damaged tables all end read-only: bad header or array CRC in either copy, copies that differ, wrong disk size, invalid entry size or count, an array size or end that overflows, both headers naming one array, a primary array that reaches the usable range, a backup array before the end of the usable range or over the backup header, fewer than 16,384 bytes reserved for the array on the primary side and, separately, on the backup side (for example 8 entries of 128 bytes with first usable LBA 4, and every CRC correct), duplicate GUID, a second `rootfs_a` or `rootfs_b` name, range outside the usable area, p5 overlapping p6.
- [ ] Before the first real write, tests prove that these are refused, for write, erase, discard and secure trim alike: one sector before p5, one sector after it, a request that crosses its start, one that crosses its end, and one whose sector sum overflows.
- [ ] After writes to p5, slot B still boots, and the storage comparison of OS-A1 shows changes in p5 only.
- [ ] The microphone records. The speaker plays from a low level.
- [ ] The camera delivers one raw frame, with its LED lit while streaming.

## Open Unknowns & Active RE Frontier

- [UNKNOWN] The names and contents of p1, p3 and p4. Settled by reading the GPT on the stock system.
- [UNKNOWN] Whether this loader splits a quoted two-slot `BOOT_ORDER`. Settled by the fallback test, with slot A first and at 0 attempts.
- [UNKNOWN] A recovery path that needs neither slot. Settled by testing the recovery key and the debug console.
- [UNKNOWN] The device on SPI3. Settled by a schematic or a trace of the stock system.
- [UNKNOWN] The loader's final memory banks and reservations, and whether the image is moved. Settled by the first console log.
- [UNKNOWN] Watchdog state at kernel entry. Settled by reading its control register.
- [UNKNOWN] How the servo bus turns around, and its signal timing. Settled by a passive capture of the stock bus.
- [UNKNOWN] The axes and signs of the `imu_to_dxl` sample, which of its registers can be written, what a broadcast write to address 64 does to it, and whether it ignores a Sync Write that does not list it. Settled by its maker's documentation or a bench setup without servos.
- [UNKNOWN] NFC part, and the bus of the depth sensor on a robot that has one. Settled by ID registers or a schematic.
- [VERIFIED-HW] The stock system runs the eMMC in HS200, at address 1. [UNKNOWN] The loader's mode and the delay settings, and the card's `WR_REL_SET`. The last is in the boot log's first lines.
- [PROVISIONAL] The 12-byte address range. Settled by comparing a joined reply with single Reads.
- Clock gates, resets and group selects for SPI, I2C2_M1, SARADC and the camera are not in the RK3566 map. Add them there from the TRM before their drivers.

## Revision Log

- 2026-12-31 · r1 · Initial Stage A board specification from the owned robot's device tree, boot environment and stock system reports.
- 2026-12-31 · r2 · Moved the head IMU to I2C3 at 0x6a from the stock start-up report, and marked the SPI3 device unknown. Added the live boot variables and servo baud rate. Made the slot B fallback conditional, with an arming order. Added full GPT checks, a separate watchdog test, the broadcast-write restriction and finer evidence tags. Corrected the USB PHY and AW2023 details.
- 2026-12-31 · r3 · Moved the environment check and a fallback test with slot A first and exhausted ahead of the first p5 write, and made any arming mismatch a rejection. Required two independent, correctly placed GPT entry arrays, checked array sizes and unique slot names. Stops are individually addressed until `imu_to_dxl` is shown to ignore Sync Writes, and Drive Mode bit 3 is checked before goals. Narrowed the Image, UART3, AW2023 reset and storage-hash statements.
- 2026-12-31 · r4 · Required the UEFI minimum of 16,384 bytes reserved for the GPT entry array on both sides, with rejection tests for each. Repeated the safe-start sequence on the restrained servo between the emergency-stop and Bus Watchdog tests.
- 2026-12-31 · r5 · Added the AW21009G registers and current rule. PWM8 and the TSADC are now in the RK3566 map.
- 2026-12-31 · r6 · Linked the audio specification, which has the clocks, resets and group selects of I2S1 and PDM.
- 2026-12-31 · r7 · Recorded the first trial and that `ramoops` does not outlive a reset. Added the boot log file in slot A as the one storage write of the first milestone.
- 2026-12-31 · r8 · Made the boot log a journal of single-sector records with their own CRC. Listed every condition for writing it, with the card modes, ext4 checksums and time limits, and what a power cut can do. Recorded the stock system's eMMC mode.
- 2026-12-31 · r9 · The boot log is only written over blocks that the file system has allocated and does not use itself. Refused indexed directories, append-only files, older descriptor checksums, card exceptions, contradictory bus settings and impossible records. A reset waits for the card.
- 2026-12-31 · r10 · Refused free inodes, inodes of extended attributes, a card mode that does not fit the host's, boots above their generation and empty progress records. One deadline bounds everything before a reset, and no write starts within 2.5 s of it.
- 2027-01-01 · r11 · Recorded the second trial: four cores, the boot log on the eMMC, and a log that stops when the boot core idles.
- 2027-01-01 · r12 · Recorded the first reading of the head IMU by MakepadOS and the cause of the idle wakes. Nothing may be sent on the servo bus before a passive capture.
- 2027-01-01 · r13 · Recorded how the loader leaves UART3, and a head IMU temperature read with its new data flag set.
- 2027-01-01 · r14 · Recorded the ID of the face LED driver, an AW21009G, and that nothing answers at the depth sensor's address on I2C3.
- 2027-01-01 · r15 · Limited the claim about the depth sensor to what was seen: no acknowledge at 0x29.
- 2027-01-01 · r16 · The twelfth trial read the same IDs on I2C3. Added the brightness arithmetic of the face LEDs and that they are to be turned off before a reset.
- 2027-01-01 · r17 · The stock servo IDs. The servo bus may get a Ping, once its clock passed the loopback and the line is idle.
- 2027-01-01 · r18 · What counts as an idle servo bus, and full fan duty during the bring-up when either sensor is hot.
- 2027-01-01 · r19 · The servo port's clock is proven by the time between two arrivals in its loopback.
- 2027-01-01 · r20 · An interrupt may not pass for the right rate, and the servo port is given back after its check.
- 2027-01-01 · r21 · Four clocks for the servo port, tried in turn, and the amplifier's probable active level.
- 2027-01-01 · r22 · The servo port's clock is compared with the crystal at the same divisor. The amplifier is active high.
- 2027-01-01 · r23 · All fifteen servos answered a Ping, without an echo, on the GPLL / 37. Reads may be sent, and a Ping to every ID.
- 2027-01-01 · r24 · A device at ID 200, probably `imu_to_dxl`, answers, and may be read. All servos have the alert bit set; on servo 10 it is an input voltage error.
- 2027-01-01 · r25 · The sample of the body's IMU at addresses 124 to 143 of ID 200, and its range of registers. Servo 10's limits: 7.0 V at most, which explains its error, and a Shutdown of 0x34, which lets torque stay on. Torque was on after a boot.
- 2027-01-01 · r26 · The environment is p2, one copy. Added the permanent boot: its files, the one counter it may change, the image's replacement in place, and the way back by the face button. The body IMU's quaternion is half-precision and its gyroscope has 17.5 mdps per count. The amplifier's active level was seen a second time.
- 2027-01-01 · r27 · The settings of all fifteen servos, and which joint each one moves.
