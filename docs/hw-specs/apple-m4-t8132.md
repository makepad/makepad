# Apple Silicon M4 (`apple,t8132`) Hardware Interface & Provenance Card

- **Target ID / Silicon:** Apple M4 (`apple,t8132`, `Donan-P` / `Donan-E` clusters; 16 KiB architectural pages)
- **Policy:** Clean-room Stage-A factual specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md)
- **Permitted Sources:** ARM Architecture Reference Manual (ARMv8/ARMv9), USB/DWC3/CDC-ACM specifications, live boot/MMIO/ADT probes on owned M4 hardware, Apple's documented `1TR` `kmutil` / `bputil` boot policy tooling, and [`os/makepad_os/docs/hw/apple/`](../../os/makepad_os/docs/hw/apple/README.md).

---

## 1. Zero Vendor Firmware Redistribution Boundary

MakepadOS **never** bundles, embeds, commits, or redistributes any Apple firmware or proprietary data:

- `iBoot`, `1TR` (One True Recovery), `SPTM` / `GL2` firmware, `LocalPolicy` signatures, live Apple Device Trees (`ADT`), and coprocessor firmwares (`DCP`, `SMC`, `ANS2`, `SEP`) remain exclusively on the owner's physical Mac.
- Stage-1 and kernel crates consume the firmware-supplied `AppleBootArgs` and live `ADT` in RAM at boot without shipping any extracted Apple binaries or trees in the repository.

---

## 2. Authorised 1TR `kmutil configure-boot` Stage-1 Handoff

- **Owner-authorised boot configuration:** MakepadOS configures a custom Stage-1 image exclusively via Apple's documented `1TR` workflow (`bputil` permissive security configuration + `kmutil configure-boot -v <sys_vol> -c <stage1>`), preserving macOS and Apple's Secure Boot / LocalPolicy trust chain untouched.
- **Stage-1 image layout (`apple_macho`):**
  - Six 16 KiB-aligned `SPTM` BootKC Mach-O segments (`__TEXT`, `__TEXT_EXEC`, `__TEXT_BOOT_EXEC`, `__PRELINK_INFO`, `__DATA`, `__LINKEDIT`) — or raw format (`kmutil configure-boot --raw --entry-point 2048 --lowest-virtual-address 0`), sharing identical bytes from offset `0x1000`.
  - `_start` opens `__TEXT_BOOT_EXEC` (one 16 KiB page), masks `DAIF`, captures `x0` (`AppleBootArgs` physical/virtual pointer), locates its runtime base via `adr`, applies `R_AARCH64_RELATIVE` relocations into file-backed `__DATA`, enables FP/SIMD (`CPACR_EL1` / `CPTR_EL2`), installs guarded `VBAR` (`stage1_io_vectors`) before running Rust, and probes addresses with `AT S1E{1,2}{R,W}` before dereferencing pointers under `SPTM`/`GL2` or `EL2`.
- **`AppleBootArgs` handoff (`0x000..0x2E0`):** Supplies `virt_base`, `phys_base`, `mem_size`, `top_of_kernel_data`, `device_tree_va`, `device_tree_len`, `command_line`, and framebuffer descriptor (`AppleBootVideo`: physical `base_addr`, `row_bytes`, `width`, `height`, pixel depth including `30 bpp` `X2R10G10B10`, `24/32 bpp` `X8R8G8B8`, `16 bpp` `R5G6B5`, `64 bpp` `Rgba16F`).

---

## 3. CPU, 16 KiB Paging, Memory Reservations & Idle Discipline

- **16 KiB translation regime:**
  - `TCR_EL1.TG0 = 2`, `TG1 = 1` (`16,384`-byte pages, `2,048` eight-byte descriptors per table: `L3 [24:14]`, `L2 [35:25]`, `L1 [46:36]`, with `L0` above bit 46).
  - Boot and kernel strictly enforce `W^X` (no writable+executable pages; JIT uses split `JitRx`/`JitRw` aliases with `sync_jit_icache`).
- **Firmware / CTRRv3 / Carveout Memory Reservation:**
  - Before initializing the frame allocator (`mm_heap`) or direct map, `apple_adt` and `apple_stage1` parse `/chosen/carveout-memory-map` (`region-id-*`), `/chosen/exclave-memory-map`, `/chosen/memory-map`, and `reserved-memory`, merging firmware carveouts, CTRR/SPTM protected spans, framebuffer, Stage-1/kernel spans, and FDT into `reserved-memory`.
  - Chainload and kernel boot reject any memory map that drops or overlaps live firmware or scanout reservations (`dropped != 0` is fatal).
- **Early SMP (`spin-table` and native wake):**
  - Secondaries boot one at a time via the FDT `spin-table` release address (or unlocked native `RVBAR` + `PMGR` registers where available), drop to `EL1`, install the boot CPU's 16 KiB tables and private 64 KiB stack, and support cooperative parking via `wfe` (`PARK_MAGIC`).
- **`wfe`-only idle & timer-polling invariant:**
  - Wait/halt loops (`apple_stage1::arch::halt`, entry parking, `apple_smp` parking, `apple_wdt` halt, `psci`) use **`wfe`** (never `wfit`, and avoid blocking `wfi` when USB/Ethernet polling is active).
  - Because `iBoot` leaves Apple's EL2 timer-FIQ gate closed on handoff, EL1 timer FIQs may not wake `wfi`; active bring-up polls `CNTVCT_EL0` / `CNTPCT_EL0` directly against `CNTFRQ_EL0`.

---

## 4. AIC3, DART IOMMU, USB-CDC & DCP Interoperability Interfaces

- **Interrupt Controller (`apple,t8132-aic3`, `AIC3` family; `AIC1`/`AIC2` compatible layers):**
  - Two named `reg` resources on `t8132`: `core` at `0x381000000` (`0x1cc000` bytes) and `event` at `0x381040000` (`0x4000` bytes).
  - Reading the `event` register acknowledges and pops `(die, type, number)` (`type == 1` for external IRQs).
  - Timers (`CNTP_CTL_EL0` / `CNTV_CTL_EL0`) signal FIQ separately and must be masked or re-armed before dispatch.
  - Fast IPI system registers: local request `S3_5_C15_C0_0`, global request `S3_5_C15_C0_1`, status/ack `S3_5_C15_C1_1`.
- **DART IOMMU (`apple,t8132-dart`, `apple,t8110-dart` profile):**
  - 16 KiB I/O page tables with hardware-enforced stream IDs (`ENABLE_STREAMS`, `DISABLE_STREAMS`, `TLB_CMD` flush with busy wait, `ERROR` / `ERROR_ADDR_LO/HI` fault reporting).
  - Every DMA master (`DWC3` USB, `ANS2` NVMe, `DCP`, `PCIe`) must bind and flush its DART stream before DMA descriptors are exposed.
- **USB-C CDC-ACM & Hotload Console (`DWC3` behind DART):**
  - Stage-1 brings up the firmware-selected `DWC3` controller in device mode using 16 KiB DART-mapped DMA slabs and TRB rings (`EP0` + Bulk IN/OUT CDC-ACM), exposing live boot console logs and authenticated `KernelKexec` (`Image` + FDT) hotload.
- **Display & DCP (`simple-framebuffer` + `apple,dcp`):**
  - Early boot renders to the physical `simple-framebuffer` (`x2r10g10b10` / `x8r8g8b8`) with explicit `dc cvac` + `dsb sy` cache cleaning.
  - Runtime display (`apple_hid_display::dcp`) communicates with the `DCP` RTKit coprocessor (`EP_DCPEXPERT = 0x37` and AFK ring-buffer / EPIC service framing over DART-mapped shared memory), requiring explicit DCP quiesce confirmation before warm kexec.
