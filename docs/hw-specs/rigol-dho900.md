# Rigol DHO800 / DHO900 (`RK3399` + `XC7Z015`) Hardware Interface & Provenance Card

- **Target ID / Silicon:** Rockchip RK3399 (dual Cortex-A72 + quad Cortex-A53) + ARM Mali-T860 MP4 + Xilinx Zynq-7000 (`XC7Z015`, PCIe `10ee:7022`)
- **Policy:** Clean-room Stage-A factual specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md)
- **Permitted Sources:** Rockchip RK3399 TRM, ARM Architecture / GICv3 / Midgard LPAE specifications, Xilinx PG195 XDMA documentation, TI LMX2582 (`SNAS680E`) & FocalTech FT5422 register specs, Synopsys DW-HDMI/DW-WDT/DW-MMC specs, live hardware probes on owned DHO800/DHO900 units, and [`os/docs/hw/dho900/`](../../os/docs/hw/dho900/README.md).

---

## 1. Zero Vendor Firmware Redistribution Boundary

MakepadOS **never** bundles, embeds, commits, or redistributes any Rigol or third-party vendor binaries:

- Stock `uboot`, `trust` (BL31/TrustZone), `parameter`, `backup`, `rigol` factory calibration partition, and stock Android partitions remain solely on the user's physical scope microSD.
- The Xilinx `XC7Z015` FPGA bitstream resides on the instrument's own QSPI flash and is never shipped in the repository or in `.mkp-dho900` releases.
- `dho900-img` operates strictly on owner-supplied hardware backups (`~/.makepad/dho900-backups/`) and open-source MakepadOS artifacts (`stage1`, `stage2`, `makepad-jit.elf`, source packs).

---

## 2. Dual-Boot & 3-Strike Recovery Contract (`MKPB` / `KRNL`)

- **Partition preservation:** One-time installation (`dho900-img install`) backs up `parameter`, `idb`, `uboot`, `trust`, `boot`, `recovery`, `backup[0..32 MiB]`, and `misc` with SHA-256 parity (`manifest.sha256`), enforces the hard `backup[0..4] == KRNL` interlock, writes the Zero-OOS `recovery.img` (`~2.5 MiB`, Stage-1 `<= 160 KiB` + compressed Stage-2 + cleaned DTB), initializes A/B `BootStrikeRecord` sectors in `misc` (LBA `32768`, sectors `128`/`136`), and flips `boot[0..4]` from `KRNL` to `MKPB` as the final atomic write.
- **Untouched partitions:** `uboot`, `trust`, `parameter`, `backup`, and `rigol` calibration are never modified.
- **3-strike automatic rollback (`max_strikes = 3`):** Each boot increments the strike counter until Stage-2 reaches healthy uptime (`21.5 s`, resetting `strikes = 0`). After three unconfirmed boots (or power cycles before `21.5 s`), the fourth power-on causes immutable Stage-1 to verify `backup[0..4] == KRNL`, restore `boot[0..4] = KRNL` with 512-byte readback verification, emit three piezo chirps on `GPIO4_A3`, and boot straight back into stock Rigol firmware.
- **Additional revert paths:** Front-panel `Default` key during early Stage-1, in-app **Reboot to Stock Rigol**, `dho900-img ota reboot-stock`, `dho900-img uninstall`, or refitting an untouched microSD card.
- **kexec iteration & pstore:** Warm RAM-only kexec uses `kexec -c -l` (never `kexec_file_load`) to preserve bootargs (`mkp_ip`, `mkp_gw`, `mkp_mac`, `mkp_ota_key`). Console output mirrors to the ramoops zone (`0x0011_0000`, size `0x000e_0000`, `persistent_ram` format) for post-reset diagnostics.

---

## 3. RK3399 SoC, Thermal, Watchdog & GICv3 Interfaces

- **Peripheral aperture:** Physical `0xF800_0000..=0xFFFF_FFFF` (128 MiB), mapped `Device-nGnRnE`.
- **Mandatory immediate safety sequence on entry:**
  1. Drive `GPIO4_A5` high before setting output direction to keep the cooling fan running across faults and warm boots (`GPIO4` base `0xff790000`).
  2. Arm DesignWare watchdog (`DW-WDT`, `0xff848000`; `TORR` at `0x04`, counter at `0x08`, restart `0x76` at `0x0c`, CR bit 0 for reset) calibrated against the architectural counter.
  3. Configure TSADC (`0xff260000`) hardware shutdown via CRU (`0xff760000`): both comparators set to code `677` (`120 °C`) at `0x40`/`0x44`, debounce `4`, `INT_EN` bits `8`/`9`, `AUTO_CON` bits `4`/`5`, then `AUTO_EN` last.
- **Interrupts & memory carveouts:** GICv3 (`GICD` at `0xfee00000`, `64 KiB`; `GICR` at `0xfef00000`, `0xc0000`). Preserve TrustZone/BL31 Secure RAM (`0x0840_0000`, `0x01e0_0000`), ITS LPI tables (`0x0240_0000`, `0x0a30_0000`), ramoops (`0x0011_0000`), live kernel, and FDT regions.
- **Clocks & pinmux:** `CRU` (`0xff760000`) / `PMUCRU` (`0xff750000`) / `GRF` (`0xff770000`) / `PMUGRF` (`0xff320000`) use hiword-write masking (`[31:16]` write-enable, `[15:0]` value).
- **Storage & network:** `DW-MMC` (`0xfe320000`, polled PIO 4-bit SD/MMC); `GMAC` (`0xfe300000`, PHY reset `GPIO3_B7`).

---

## 4. Mali-T860 MP4 GPU Interface (`0xff9a_0000`)

- **Identity & power-up:** Product ID `0x0860` (`GPU_ID` `[31:16]`), Midgard v5 `r2p0`, 4 shader cores. Soft-reset, wait for reset-complete, power L2 then tiler/shader cores from `PRESENT` masks, and wait for `READY` before job submission.
- **4-level 4 KiB LPAE MMU (`AS0..AS7`):**
  - Walks 48-bit GPU VAs across 4 levels (9 bits per level: `L0..L3`, 4 KiB pages).
  - Leaf ATE descriptor (`ENTRY_IS_ATE = 0b01`): bit `6` = `READ_ENABLE`, bit `7` = `WRITE_ENABLE`, bit `10` = `AF` (Access Flag). Programmed via `AS_TRANSTAB_LO/HI`.
  - Renders `VERTEX -> TILER -> FRAGMENT` job chains and flushes L2 prior to VOP scanout presentation.
- **Fragment shaders that can discard (Midgard v5):**
  - Renderer State Descriptor word 4 (`+0x10`) fragment property bits: `10` = force early Z, `12` = shader contains discard, `13` = shader has side effects, `14` = shader reads tilebuffer, `15` = forward pixel kill. `[COMMUNITY-RE]`
  - A shader that can discard sets neither bit `10` nor bit `15`. `[COMMUNITY-RE]`
  - Bit `12` needs a depth/stencil buffer attached to the framebuffer descriptor and an active depth or stencil test. In every other case set bit `14` and leave bit `12` clear: the hardware mishandles bit `12` when there is no depth buffer. `[COMMUNITY-RE]`
  - Depth held only in the tile buffer (cleared at pass start, no depth/stencil extension or writeback in the framebuffer descriptor) counts as no depth buffer. A discarded fragment has no depth write to suppress there, so bit `14` is right whether or not the draw tests depth. `[PROVISIONAL]`
  - With bit `12` set and no attached depth buffer, draws whose shader can discard were absent from every inspected capture that should show them on an owned unit, both without a depth test and with a less-or-equal test against the in-tile clear value. Draws without discard in the same passes were visible. `[PROVISIONAL]`
  - The 48-bit extended branch word for a discard (`op` = `4`) carries destination tag `0` and the constant `2` in its offset field. The constant is part of the encoding, not a displacement. The condition field works as for any extended branch. `[COMMUNITY-RE]`
  - **Tilebuffer writeout retry (`WriteOut`, `op` = `7`):** On Mali-T860 `r2p0` hardware probes with RSD word 4 bit `14` set (no attached depth buffer), a fragment shader whose `WriteOut` extended branch targets `EndOfShader` (tag `1`, offset `0`) writes zero pixels — even when the shader executes no `discard` (`T_CLIP_STATE_ONLY`) or skips a never-taken `discard` (`T_CLIP_NEVER`, `T_STROKE`). The same never-taken-discard shader with bit `14` clear paints normally (`T_CLIP_NEVER_NO_STATE`), and with bit `14` set it paints normally as soon as the `WriteOut` extended branch targets its own bundle (`dest_tag = write.tag()`, `offset = -(write.quadwords() as i32)`, `T_CLIP_NEVER_REPEAT`). The hardware retries a stalled tilebuffer writeout by taking the `WriteOut` branch target, so the writeout bundle must branch back to itself and its ALU `r0` write must be idempotent across repeated executions (never overwriting a source register in place with a non-identity swizzle or format conversion). `[VERIFIED-HW]`
  - **Varying record byte offsets:** Four-lane `f32` varyings at byte offsets `4`, `8`, `12`, and `20` (flat and perspective, with distinct neighbouring lanes) all store and load exact values on Mali-T860 `r2p0` (`T_VARY_FLAT_4/8/12/20`, `T_VARY_PERSPECTIVE_20`, `T_VARY_NEIGHBOURS_20`). `[VERIFIED-HW]`

---

## 5. Zynq-7000 FPGA (`XC7Z015`), PCIe/XDMA & SPI1 Interface

- **SPI1 slot boot (`0xff1d_0000`, mode 0, 8-bit MSB first, 10 MHz):** The FPGA owns its QSPI flash and boots an existing slot on a `BOOT` wire command (`0d 42 4f 4f 54 0d 00 40 00 00` for the main slot). No raw FPGA bitstream is transmitted by the host.
- **PCIe Gen2 x2 link & XDMA (`10ee:7022`, bus 1 dev 0 fn 0):**
  - Outbound AXI window `0xf800_0000`, APB `0xfd00_0000`, 30× 1 MiB memory windows from `0xfa00_0000`.
  - Assert `PERST#` (`GPIO2_C2`), enable PHY/clocks, hold refclk stable `>= 100 ms` before releasing reset, train Gen1 then Gen2 x2. Link-up requires `BASIC_STATUS1` (`APB +0x48`) bits `[21:20]` both set.
  - Before issuing an FPGA `BOOT` request, quiesce XDMA, discard BAR mappings, and tear down PCIe; after re-training, validate `BAR1 +0x4000` (`0xe2072115` main vs `0xe1060816` factory).
  - Reference BAR allocation: `BAR0` (`0xfa00_0000`, `64 KiB` Xilinx PG195 XDMA scatter-gather DMA engine), `BAR1` (`0xfa01_0000`, `32 KiB` instrument/SPU/SCU/trigger registers).
- **Clock & AFE buses:** LMX2582 3-wire (`GPIO0_A6` LE, `GPIO0_A3` SCLK, `GPIO0_A2` SDIO; 24-bit MSB first, `1.25 GHz` sample clock verified at `BAR1 +0x1210` count `62494..62506`); four RT1642 AFEs over GPIO SPI (`GPIO2_B3/B2/B1`, CS `GPIO2_B4/A2/A5/A4`).

---

## 6. Display (`MIPI-DSI` / `DW-HDMI`) & Touch (`FT5422`) Interfaces

- **LCD + HDMI multi-head:** `VOPL` drives the `1024×600` MIPI-DSI panel (`PWM0` backlight `25 µs` period, `GPIO1_C2`/`C4` enable/reset); `VOPB` feeds `DW-HDMI` (`GRF_SOC_CON20` bit 6 = `0`).
- **DW-HDMI power/clock gate ordering:** Must power `PD_VIO` (bit 20) / `PD_HDCP` (bit 24) in `PMU_PWRDN_CON` (`PMU +0x14`), wait `PMU_PWRDN_ST` (`+0x18`), clear `PMU_BUS_IDLE_REQ` (`+0x60`) bits `17..19` & `22` (VIO/VOPB/VOPL/HDCP), and ungate `CRU_CLKGATE_CON11` / `CON29` **before** any HDMI MMIO access to avoid bus stalls. `GPIO4_C0/C1` route E-DDC/EDID reads via the DW-HDMI DDC master (`GRF_GPIO4C_IOMUX` func 3; DDC/CI is refused on this master).
- **DW-HDMI TMDS PHY:** HPD reads 0 until `PHY_CONF0` bit 2 (`ENHPDRXSENSE`) is set, and the PHY answers only once the active-high `MC_PHYRSTZ` is written 0. PLL and driver settings, their derivation and the mode-set order are in [`rk3399-soc-io-map.md`](../../os/docs/hw/dho900/rk3399-soc-io-map.md), "HDMI transmitter bring-up".
- **FT5422 capacitive touch (`I2C2`, address `0x38`):** Active-low reset `GPIO4_A7` (hold `5 ms`, wait `300 ms`), falling-edge IRQ `GPIO4_A6`, chip ID `0x54`. Read contact count from `0x02` (`[3:0]`, max 10 contacts) and 6-byte contact descriptors starting at `0x03`, mapped to `1024×600`.
