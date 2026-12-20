# Raspberry Pi 5 (`RP1` I/O Controller) Hardware Interface & Provenance Card

- **Target ID / Silicon:** Raspberry Pi `RP1` Southbridge / I/O Controller (PCIe Gen 2 x4 Endpoint, VID `0x1DE4` : DID `0x0001`, C0 stepping) paired with Broadcom `BCM2712` SoC (companion spec: [rpi5-bcm2712-soc.md](rpi5-bcm2712-soc.md))
- **Policy:** Clean-room Stage-A factual specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md). Contains strictly unprotectable hardware interface facts — zero third-party source code, zero vendor firmware binaries, zero Devicetree blobs.
- **Permitted Sources:** Official Raspberry Pi *RP1 Peripherals* Datasheet, PCI Express Base Specification r3.0 (MSI-X & BARs), Cadence Gigabit Ethernet MAC (GEM) programmer's reference (AMD/Xilinx UG585 / UG1087 public TRMs), IEEE 802.3 Clause 22 MDIO & RGMII v2.0 specifications, Broadcom BCM54213PE PHY public specifications, Intel xHCI Specification v1.2, ARM PrimeCell PL011 UART TRM, and public community interoperability register facts.

### Provenance Tag Legend

| Tag | Meaning |
| --- | --- |
| `[VENDOR-DOC]` | Confirmed in the official Raspberry Pi *RP1 Peripherals* Datasheet or vendor TRM (ARM, Cadence/AMD UG585/UG1087, Broadcom). |
| `[STANDARD]` | Defined by an open industry standard (PCIe, xHCI 1.2, IEEE 802.3 Clause 22 MDIO, RGMII v2.0). |
| `[COMMUNITY-RE]` | Publicly documented unprotectable hardware interoperability fact (MMIO offset, bitfield, IRQ number, or shadow register) supplementing vendor datasheets. |
| `[PROVISIONAL]` | Expected hardware behavior or board-wiring detail requiring confirmation via live hardware probe telemetry on an owned Raspberry Pi 5 during Stage-B bring-up. |
| `[UNKNOWN]` | Undocumented silicon internal detail explicitly excluded from Day-1 bring-up. |

---

## 1. RP1 PCIe Endpoint Architecture, BARs & Memory Map

### 1.1 PCIe Identity & BAR Layout `[VENDOR-DOC]` `[STANDARD]` `[COMMUNITY-RE]`

The RP1 connects to the BCM2712 via `pcie2` (`0x10_0012_0000`) over an internal 4-lane PCIe Gen 2 link (5.0 GT/s per lane, ~2 GB/s aggregate). On Raspberry Pi 5, the SPI EEPROM trains this link and enumerates RP1 at Bus `1`, Device `0`, Function `0` (`01:00.0`) before kernel handoff.

| PCIe Field / Resource | Value | Role & Access Notes | Tag |
| --- | --- | --- | --- |
| Vendor ID / Device ID | **`0x1DE4` : `0x0001`** | Raspberry Pi Trading Ltd. (`0x1DE4`), RP1 C0 (`0x0001`). | `[VENDOR-DOC]` |
| **BAR0** | 16 KiB (`0x4000`) MMIO `[PROVISIONAL]` | PCIe MSI-X Table & Pending Bit Array (PBA); read exact CPU physical address from PCIe config space (`0x10`) + `pcie2` outbound window translation. | `[VENDOR-DOC]` `[PROVISIONAL]` |
| **BAR1** | **4 MiB (`0x40_0000`) MMIO** at CPU PA **`0x1F_0000_0000`** | Primary RP1 peripheral address space (`0x4000_0000..0x403F_FFFF` in RP1's internal 32-bit bus map). Map `Device-nGnRnE` (2× 2 MiB blocks at `VA_MMIO_BASE + 0x1F_0000_0000`). | `[VENDOR-DOC]` `[COMMUNITY-RE]` |
| **BAR2** | 64 KiB (`0x1_0000`) MMIO `[PROVISIONAL]` | RP1 internal Shared SRAM (`0x2000_0000` internal view). | `[VENDOR-DOC]` `[PROVISIONAL]` |

- **Atomic Register Aliasing (`[VENDOR-DOC]`):**
  - Standard RP1 APB peripherals (GPIO `IO_BANK`, `SYS_RIO`, `PADS`, `CLOCKS_MAIN`, etc.) expose a 16 KiB window with four 4 KiB aliases:
    - `+0x0000`: Normal Read/Write
    - `+0x1000`: Atomic Bitwise XOR on write
    - `+0x2000`: Atomic Bitwise SET on write (W1S)
    - `+0x3000`: Atomic Bitwise CLEAR on write (W1C)
  - **Exception — `PCIE_APBS` (`BAR1 + 0x10_8000`):** Uses smaller 2 KiB / 1 KiB sub-aliases (`+0x000` RW, `+0x800` SET, `+0xC00` CLR; see Section 3.1).

### 1.2 RP1 Peripheral Address Map (Offsets Relative to `BAR1 = 0x1F_0000_0000`) `[VENDOR-DOC]` `[COMMUNITY-RE]`

| BAR1 Offset | RP1 Internal Addr | Default Pi 5 CPU PA | Block | Function |
| ---: | ---: | ---: | --- | --- |
| `+0x00_0000` | `0x4000_0000` | `0x1F_0000_0000` | `SYSINFO` | Chip ID, revision, platform registers |
| `+0x00_4000` | `0x4000_4000` | `0x1F_0000_4000` | `TBMAN` / `SYSCFG` | System configuration / testbench manager |
| `+0x01_8000` | `0x4001_8000` | `0x1F_0001_8000` | `CLOCKS_MAIN` | Main PLLs, clock muxes, dividers, enables |
| `+0x03_0000` | `0x4003_0000` | `0x1F_0003_0000` | `UART0` | ARM PL011 UART0 (40-pin header GPIO 14/15) |
| `+0x03_4000`..`+0x04_4000` | `0x4003_4000`..`0x4004_4000` | `0x1F_0003_4000`.. | `UART1..UART5` | Additional PL011 UART instances (stride `0x4000`) |
| `+0x0D_0000` | `0x400D_0000` | `0x1F_000D_0000` | `IO_BANK0` | GPIO Bank 0 (pins 0..27) pinmux & IRQ status/ctrl |
| `+0x0D_4000` | `0x400D_4000` | `0x1F_000D_4000` | `IO_BANK1` | GPIO Bank 1 (pins 28..33, incl. onboard controls) |
| `+0x0D_8000` | `0x400D_8000` | `0x1F_000D_8000` | `IO_BANK2` | GPIO Bank 2 (pins 34..53) |
| `+0x0E_0000` | `0x400E_0000` | `0x1F_000E_0000` | `SYS_RIO0` | Rapid I/O (direct GPIO OUT/OE/IN) Bank 0 |
| `+0x0E_4000` | `0x400E_4000` | `0x1F_000E_4000` | `SYS_RIO1` | Rapid I/O Bank 1 |
| `+0x0E_8000` | `0x400E_8000` | `0x1F_000E_8000` | `SYS_RIO2` | Rapid I/O Bank 2 |
| `+0x0F_0000` | `0x400F_0000` | `0x1F_000F_0000` | `PADS_BANK0` | Electrical pad control (pulls, drive, voltage) Bank 0 |
| `+0x0F_4000` / `+0x0F_8000` | `0x400F_4000` / `0x400F_8000` | `0x1F_000F_4000` / `8000` | `PADS_BANK1/2` | Electrical pad control Banks 1 & 2 |
| **`+0x10_0000`** | `0x4010_0000` | **`0x1F_0010_0000`** | **`ETH` (Cadence GEM)** | **Gigabit Ethernet MAC (RGMII to BCM54213PE)** |
| **`+0x10_8000`** | `0x4010_8000` | **`0x1F_0010_8000`** | **`PCIE_APBS`** | **RP1 PCIe Endpoint Bridge & MSI-X CFG (`0..60`)** |
| **`+0x20_0000`** | `0x4020_0000` | **`0x1F_0020_0000`** | **`USBH0` (xHCI0)** | **Synopsys DWC3 v3.30b USB 3.0 xHCI Host 0 (1 MiB)** |
| **`+0x30_0000`** | `0x4030_0000` | **`0x1F_0030_0000`** | **`USBH1` (xHCI1)** | **Synopsys DWC3 v3.30b USB 3.0 xHCI Host 1 (1 MiB)** |

---

## 2. RP1 Inbound DMA Addressing into BCM2712 System RAM `[COMMUNITY-RE]` `[VENDOR-DOC]`

**CRITICAL INVARIANT:** RP1 bus-master peripherals (Cadence GEM Ethernet and both DWC3 xHCI USB 3.0 controllers) do **NOT** use raw CPU physical addresses starting at `0x00_0000_0000` for DMA into BCM2712 LPDDR4X RAM!

- **Inbound Translation Window (`pcie2` `dma-ranges`):** The BCM2712 `pcie2` Root Complex maps a **64 GiB inbound PCIe address aperture** starting at PCIe bus address **`0x10_0000_0000`** (`64 GiB`, bit 36 set) down to BCM2712 CPU physical RAM starting at `0x00_0000_0000`:
  $$\text{RP1 DMA Bus Address} = \text{CPU Physical Address} + \texttt{0x0000\_0010\_0000\_0000}$$
  - Example: A buffer at CPU physical address `0x00_0123_4000` MUST be programmed into RP1 GEM descriptors, `RBQP`/`RBQPH`, `TBQP`/`TBQPH`, and xHCI DCBAA / CRCR / ERST / TRB data pointers as **`0x0000_0010_0123_4000`** (`lo = 0x0123_4000`, `hi = 0x0000_0010`).
  - Writing raw `0x00_0123_4000` (`hi = 0`) targets RP1's internal local address space rather than BCM2712 host RAM, causing silent DMA faults (`BNA` / `HRESP` on GEM, stalled command/transfer rings on xHCI).
- **32-Bit vs 64-Bit DMA Requirement:** Because `0x10_0000_0000` exceeds 32 bits, **every RP1 DMA master MUST be configured for 64-bit addressing** (`DMACFG.ADDR64 = 1` on Cadence GEM; native 64-bit addressing `HCCPARAMS1.AC64 = 1` on xHCI).
- **Dynamic Verification Rule:** Always verify the inbound offset at boot by reading `pcie2`'s `dma-ranges` from the live DTB and cross-checking `RC_BAR2_CONFIG_LO/HI` + `UBUS_BAR2_CONFIG_REMAP` (`0x10_0012_4034`, `0x10_0012_40AC`) in case a future EEPROM build alters the inbound window base (`[PROVISIONAL]`).
- **Cache Coherency:** PCIe2 inbound DMA from RP1 is **non-coherent** with Cortex-A76 L1/L2 caches (`[COMMUNITY-RE]` `[PROVISIONAL: verify whether `dma-coherent` is absent on `pcie2` in live DTB]`). Allocate descriptor rings and DMA pools in `NormalNcDma` (`VA_DMA_BASE`) OR execute explicit `dc cvac` + `dsb sy` before device reads and `dc ivac` + `dsb sy` after device writes.

---

## 3. RP1 MSI-X & Interrupt Controller (`BAR1 + 0x10_8000`) `[VENDOR-DOC]` `[COMMUNITY-RE]`

### 3.1 `PCIE_APBS` MSI-X Routing Registers (`0x1F_0010_8000`) `[COMMUNITY-RE]`

RP1 multiplexes 61 internal peripheral interrupt lines (`hwirq = 0..60`) directly onto 61 PCIe MSI-X vectors (`0..60`). Each vector writes its configured PCIe MSI-X Table entry (in RP1 `BAR0`) to the BCM2712 `mip0` doorbell (`0x0000_00FF_FFFF_F000`, `MsgData = hwirq`), which raises GIC-400 SPI `128 + hwirq` (INTID `160 + hwirq`, edge-rising).

- **Register Base:** `RP1_PCIE_APBS = BAR1 + 0x10_8000` (`0x1F_0010_8000`).
- **Atomic Alias Offsets (within `RP1_PCIE_APBS`):**
  - `REG_RW  = +0x000` (normal read/write)
  - `REG_SET = +0x800` (atomic W1S)
  - `REG_CLR = +0xC00` (atomic W1C)
- **Per-Interrupt Config Register:**
  $$\texttt{MSIX\_CFG}(n) = \texttt{0x008} + 4 \times n \quad (n \in 0..=60)$$
  - Normal access: `BAR1 + 0x10_8000 + 0x008 + 4*n`
  - Atomic SET: `BAR1 + 0x10_8808 + 4*n`
  - Atomic CLR: `BAR1 + 0x10_8C08 + 4*n`

| Bit | Name | Semantics |
| :---: | --- | --- |
| `0` | `ENABLE` | `1` = allow peripheral interrupt `n` to generate PCIe MSI-X vector `n`. |
| `1` | `TEST` | `1` = force a software test MSI-X message on vector `n`. |
| `2` | `IACK` | Write `1` (via `REG_SET`) to **re-arm** the level-to-edge latch after servicing a level-triggered peripheral ISR. |
| `3` | `IACK_EN` | `1` = enable level-to-edge latching (after firing once, vector `n` is suppressed until software writes `IACK = 1`). **Required for level-triggered peripherals** (GEM `ETH`, `UART0..5`, `IO_BANK0..2`, etc.) to avoid lost or storming interrupts. Leave `0` for native edge-triggered sources (`USBHOST0*`, `USBHOST1*` `[COMMUNITY-RE]` `[PROVISIONAL]`). |

### 3.2 End-to-End RP1 -> BCM2712 MSI-X Bring-Up & ISR Protocol `[STANDARD]` `[COMMUNITY-RE]`

1. **Discover MSI-X Table in RP1 PCIe Config Space (`01:00.0` via `pcie2` `EXT_CFG`):** Walk the PCI capability list to find Capability ID `0x11` (MSI-X). Read Table Size (`N - 1`), Table BIR (BAR index, typically `BAR0`), and Table Offset.
2. **Program PCIe MSI-X Table Entry `n` (16 bytes each at `msix_table_base + 16*n`):**
   - `+0x00` `MsgAddrLo = 0xFFFF_F000` (`mip0` doorbell low 32 bits)
   - `+0x04` `MsgAddrHi = 0x0000_00FF` (`mip0` doorbell high 32 bits)
   - `+0x08` `MsgData   = n` (vector index `0..60`, `mip0` `msi-offset = 0`)
   - `+0x0C` `VectorCtl = 0` (bit 0 = `0` -> unmasked)
3. **Enable Global MSI-X:** In RP1 PCIe Config Space MSI-X Capability Message Control register, set bit `15` (`MSI-X Enable = 1`) and clear bit `14` (`Function Mask = 0`). Ensure PCI Command register bit `10` (`INTx Disable = 1`) and bit `2` (`Bus Master Enable = 1`).
4. **Configure BCM2712 `mip0` (`0x10_0013_0000`) & GIC-400 (`0x10_7FFF_9000`):**
   - Set `mip0` `MIP_INT_CFGL/H_HOST` bit `n = 1` (edge mode); clear `MIP_INT_MASKL/H_HOST` bit `n = 0` (unmasked); mask VPU (`0xFFFF_FFFF`).
   - Configure GIC-400 SPI `128 + n` (INTID `160 + n`) as **edge-rising** (`0b10`) in `GICD_ICFGR`, route to target CPU in `GICD_ITARGETSR`, and enable in `GICD_ISENABLER`.
5. **Enable RP1 `MSIX_CFG(n)`:**
   - For **level-triggered** peripherals (e.g., `ETH = 6`, `UART0 = 25`, `IO_BANK0 = 0`): write `ENABLE | IACK_EN | IACK` (`0x0D`) via `REG_SET` (`BAR1 + 0x10_8808 + 4*n`).
   - For **edge-triggered** peripherals (e.g., `USBHOST0` `30..34`, `USBHOST1` `35..39`): write `ENABLE` (`0x01`) via `REG_SET`.
6. **ISR Handling:**
   - CPU reads `raw_iar = GICC_IAR` (`id = raw_iar & 0x3FF`; RP1 vector `n = id - 160`).
   - Service peripheral & clear peripheral interrupt status (e.g., GEM `ISR`/`RSR`/`TSR`, xHCI `USBSTS`/`IMAN.IP`).
   - For **level-triggered** vectors (`IACK_EN == 1`): write `IACK` (`1 << 2`) to `BAR1 + 0x10_8808 + 4*n` (`REG_SET`) **after** clearing the peripheral status so any still-pending condition immediately generates a fresh MSI-X edge!
   - Write `GICC_EOIR = raw_iar`.

### 3.3 Complete RP1 Peripheral Interrupt Table (`0..60`) `[VENDOR-DOC]` `[COMMUNITY-RE]`

| RP1 `hwirq` | Signal Name | GIC SPI (`128+n`) | GIC INTID (`160+n`) | Trigger (`IACK_EN`) | Subsystem |
| ---: | --- | ---: | ---: | --- | --- |
| **`0`** | `RP1_INT_IO_BANK0` | `128` | `160` | Level (`1`) | GPIO Bank 0 (40-pin header GPIOs 0..27) |
| `1` | `RP1_INT_IO_BANK1` | `129` | `161` | Level (`1`) | GPIO Bank 1 (GPIOs 28..33) |
| `2` | `RP1_INT_IO_BANK2` | `130` | `162` | Level (`1`) | GPIO Bank 2 (GPIOs 34..53) |
| `3` / `4` | `AUDIO_IN` / `AUDIO_OUT` | `131` / `132` | `163` / `164` | Level (`1`) | Audio input / output |
| `5` | `RP1_INT_PWM0` | `133` | `165` | Level (`1`) | PWM Controller 0 |
| **`6`** | **`RP1_INT_ETH`** | **`134`** | **`166`** | **Level (`1`)** | **Cadence GEM Gigabit Ethernet MAC** |
| `7..13` | `RP1_INT_I2C0..6` | `135..141` | `167..173` | Level (`1`) | I2C Controllers 0..6 |
| `14..16` | `RP1_INT_I2S0..2` | `142..144` | `174..176` | Level (`1`) | I2S Controllers 0..2 |
| `17..18` | `RP1_INT_SDIO0..1` | `145..146` | `177..178` | Level (`1`) | SDIO Controllers 0..1 |
| `19..24` | `RP1_INT_SPI0..5` | `147..152` | `179..184` | Level (`1`) | SPI Controllers 0..5 |
| **`25`** | **`RP1_INT_UART0`** | **`153`** | **`185`** | **Level (`1`)** | **PL011 UART0 (40-pin header)** |
| `26..29` | `RP1_INT_TIMER_0..3` | `154..157` | `186..189` | Level (`1`) | RP1 Timers 0..3 |
| **`30`** | **`RP1_INT_USBHOST0`** | **`158`** | **`190`** | Edge (`0`) `[PROVISIONAL]` | **xHCI0 Main / Interrupter** |
| **`31..34`** | **`RP1_INT_USBHOST0_0..3`** | **`159..162`** | **`191..194`** | Edge (`0`) `[PROVISIONAL]` | **xHCI0 Interrupters 0..3** |
| **`35`** | **`RP1_INT_USBHOST1`** | **`163`** | **`195`** | Edge (`0`) `[PROVISIONAL]` | **xHCI1 Main / Interrupter** |
| **`36..39`** | **`RP1_INT_USBHOST1_0..3`** | **`164..167`** | **`196..199`** | Edge (`0`) `[PROVISIONAL]` | **xHCI1 Interrupters 0..3** |
| `40` | `RP1_INT_DMA` | `168` | `200` | Level (`1`) | RP1 Internal DMA Engine |
| `41` | `RP1_INT_PWM1` | `169` | `201` | Level (`1`) | PWM Controller 1 |
| `42..46` | `RP1_INT_UART1..5` | `170..174` | `202..206` | Level (`1`) | PL011 UART1..UART5 |
| `47..48` | `RP1_INT_MIPI0..1` | `175..176` | `207..208` | Level (`1`) | MIPI DSI/CSI 0..1 |
| `49` | `RP1_INT_VIDEO_OUT` | `177` | `209` | Level (`1`) | Composite Video Out (VEC) |
| `50..51` | `RP1_INT_PIO_0..1` | `178..179` | `210..211` | Level (`1`) | PIO State Machine Blocks 0..1 |
| `52` | `RP1_INT_ADC_FIFO` | `180` | `212` | Level (`1`) | ADC FIFO |
| `53` | `RP1_INT_PCIE_OUT` | `181` | `213` | Level (`1`) | PCIe Outbound / Bridge |
| `54..56` | `RP1_INT_SPI6..8` | `182..184` | `214..216` | Level (`1`) | SPI Controllers 6..8 |
| `57..59` | `PROC_MISC` / `SYSCFG` / `CLOCKS` | `185..187` | `217..219` | Level (`1`) | System / Clocks |
| `60` | `RP1_INT_VBUSCTRL` | `188` | `220` | Level (`1`) | USB VBUS Overcurrent / Control |

---

## 4. RP1 Gigabit Ethernet (`Cadence GEM / MACB` + `BCM54213PE` PHY)

- **MAC MMIO Base:** `BAR1 + 0x10_0000` (`0x1F_0010_0000`, size `0x4000`, `compatible = "raspberrypi,rp1-gem", "cdns,macb"`).
- **Interrupt:** `RP1_INT_ETH` (`hwirq = 6`, GIC SPI `134`, INTID `166`, level-triggered -> `IACK_EN = 1`).
- **PHY:** Broadcom **`BCM54213PE`** Gigabit Ethernet Transceiver over **RGMII-ID** (`rgmii-id`), MDIO address **`0x01`** (scan `0..31` fallback if `0xFFFF`).
- **MAC Address Discovery:** Read `local-mac-address` property from the DTB Ethernet node, or query VideoCore Mailbox tag `0x0001_0003` (`GET_BOARD_MAC_ADDRESS`).

### 4.1 Cadence GEM / MACB Register Map (`0x1F_0010_0000`) `[VENDOR-DOC]` `[STANDARD]`

| Offset | Register | Key Bitfields & Semantics |
| ---: | --- | --- |
| `+0x000` | `NCR` | Network Control: Bit `1` `LB` (local loopback), Bit `2` `RXEN`, Bit `3` `TXEN`, Bit `4` `MPE` (MDIO Management Port Enable), Bit `5` `CLRSTAT`, Bit `9` `TSTART` (write `1` to start TX DMA), Bit `10` `THALT`. |
| `+0x004` | `NCFGR` | Network Config: Bit `0` `SPD` (`0`=10M, `1`=100M), Bit `1` `FD` (1=Full Duplex), Bit `4` `CAF` (promiscuous), Bit `5` `NBC` (no broadcast), Bit `8` `BIG` (1536 B RX), Bit `10` `GIGE` (1=1000 Mbps), Bit `13` `PAE` (pause), Bits `[15:14]` `RBOF` (RX byte offset `0..3`), Bit `17` `DRFCS` (strip 4-byte RX CRC), Bits `[20:18]` `CLK` (MDC divisor: `000`=/8, `001`=/16, `010`=/32, `011`=/48, `100`=/64, `101`=/96, `110`=/128, `111`=/224; keep MDC `<= 2.5 MHz`), Bits `[22:21]` `DBW` (`01`=64-bit bus), Bit `24` `RXCOEN`. |
| `+0x008` | `NSR` | Network Status (RO): Bit `1` `MDIO` pin, Bit `2` `IDLE` (**poll `IDLE == 1` before and after `MAN` MDIO writes**). |
| `+0x00C` | `UR` | User Register: Bit `0` `RGMII` mode select on GEM variants exposing `UR` (`[COMMUNITY-RE]` `[PROVISIONAL: read back on live RP1]`). |
| `+0x010` | `DMACFG` | DMA Config: Bits `[4:0]` `FBLDO` (burst length: `0x04` INCR4 / `0x10` INCR16), Bits `[9:8]` `RXBMS` (`0b11` = full RX SRAM), Bit `10` `TXPBMS` (`1` = full TX SRAM), Bit `11` `TXCOEN`, Bits `[23:16]` `DRBS` (RX buffer size in **64-byte** units, e.g., `24` = 1536 B or `32` = 2048 B), Bit `24` `DDRP` (discard RX on no buffer), **Bit `30` `ADDR64` (`1` = 64-bit DMA descriptors — MANDATORY on RP1!)**. |
| `+0x014` | `TSR` | Transmit Status (W1C): Bit `0` `UBR`, Bit `1` `COL`, Bit `2` `RLE`, Bit `3` `TGO` (RO active), Bit `4` `BEX` (bus error), Bit `5` `COMP` (TX complete), Bit `6` `UND`. |
| `+0x018` | `RBQP` | RX Descriptor Queue Base Address Low (`[31:2]`, 4-byte/16-byte aligned DMA bus address low 32 bits). |
| `+0x01C` | `TBQP` | TX Descriptor Queue Base Address Low (`[31:2]`). |
| `+0x020` | `RSR` | Receive Status (W1C): Bit `0` `BNA` (Buffer Not Available), Bit `1` `REC` (Frame Received), Bit `2` `OVR` (RX Overrun). |
| `+0x024` | `ISR` | Interrupt Status (clear-on-read or W1C per `DCFG1` `[PROVISIONAL]`): Bit `1` `RCOMP`, Bit `2` `RXUBR`, Bit `3` `TXUBR`, Bit `4` `TUND`, Bit `6` `TXERR`, Bit `7` `TCOMP`, Bit `10` `ROVR`, Bit `11` `HRESP`. |
| `+0x028` / `+0x02C` / `+0x030` | `IER` / `IDR` / `IMR` | Interrupt Enable (W1S) / Disable (W1C) / Mask (RO, `1` = masked). Same bit layout as `ISR`. |
| `+0x034` | `MAN` | PHY Maintenance (Clause 22 MDIO): `[31:30] = 0b01` (Clause 22 SOF), `[29:28]` Op (`0b01` Write, `0b10` Read), `[27:23]` `PHYA` (5-bit PHY addr), `[22:18]` `REGA` (5-bit reg addr), `[17:16] = 0b10` (Turnaround), `[15:0]` `DATA`. |
| `+0x088` | `SA1B` | Specific MAC Address 1 Bottom: `mac[0] \| (mac[1]<<8) \| (mac[2]<<16) \| (mac[3]<<24)`. **Write `SA1B` BEFORE `SA1T`** (writing `SA1B` disables slot 1 until `SA1T` is written). |
| `+0x08C` | `SA1T` | Specific MAC Address 1 Top: `mac[4] \| (mac[5]<<8)`. |
| `+0x280..+0x294` | `DCFG1..DCFG6` | Hardware Capability Registers (RO). `DCFG6[23]` (`DAW64`) confirms 64-bit DMA address support; `DCFG6[7:0]` lists implemented priority queues (if extra queues exist, park unused `TBQP_Q1..Qn` / `RBQP_Q1..Qn` at a dummy descriptor with `USED=1, WRAP=1`!). |
| `+0x4C8` | `TBQPH` | TX Descriptor Queue Base Address Upper 32 bits (`dma_addr >> 32`; e.g., `0x0000_0010` for low RAM). |
| `+0x4D4` | `RBQPH` | RX Descriptor Queue Base Address Upper 32 bits (`dma_addr >> 32`). |

### 4.2 64-Bit Buffer Descriptor Layouts (`DMACFG.ADDR64 = 1`) `[VENDOR-DOC]`

Because RP1 inbound DMA addresses have bit 36 set (`cpu_pa + 0x10_0000_0000`), **32-bit (2-word) descriptors CANNOT address BCM2712 RAM**. Enable `DMACFG.ADDR64 = 1` (without extended PTP timestamp words) to use **16-byte (4×32-bit word) descriptors**, aligned to 16 bytes in DMA memory:

#### Receive Buffer Descriptor (16 Bytes, Little-Endian)

| Word | Offset | Bits | Field & Ownership Semantics |
| --- | ---: | --- | --- |
| **Word 0** | `+0x00` | `[31:2]` | `buf_dma_lo[31:2]` — Lower 32 bits of 4-byte-aligned RX buffer DMA address (`(cpu_pa + 0x10_0000_0000) & !0x3`). |
| | | `1` | `WRAP` — `1` on the **last** descriptor in the ring to loop back to `RBQP`/`RBQPH`. |
| | | `0` | **`USED` (Ownership)** — Software initializes to **`0`** (owned by GEM hardware). Hardware writes **`1`** after depositing a frame. Software clears back to `0` after consuming the frame (write Word 0 last with release barrier!). |
| **Word 1** | `+0x04` | `[12:0]` | `LEN` — Received frame length in bytes (excluding FCS if `NCFGR.DRFCS = 1`). |
| | | `14` | `SOF` — Start of Frame (`1` for single-buffer frames). |
| | | `15` | `EOF` — End of Frame (`1` for single-buffer frames). |
| | | `31` | `BCAST` — Broadcast address matched. |
| **Word 2** | `+0x08` | `[31:0]` | `buf_dma_hi` — Upper 32 bits of 64-bit RX buffer DMA address (`(cpu_pa + 0x10_0000_0000) >> 32`). |
| **Word 3** | `+0x0C` | `[31:0]` | `0` (reserved). |

#### Transmit Buffer Descriptor (16 Bytes, Little-Endian)

| Word | Offset | Bits | Field & Ownership Semantics |
| --- | ---: | --- | --- |
| **Word 0** | `+0x00` | `[31:0]` | `buf_dma_lo` — Lower 32 bits of TX buffer DMA address (byte-aligned allowed). |
| **Word 1** | `+0x04` | `[13:0]` | `LEN` — Transmit buffer length in bytes (`60..1514` without FCS; GEM pads/appends FCS if `NO_CRC = 0`). |
| | | `15` | **`LAST`** — `1` = last buffer of the Ethernet frame. |
| | | `16` | `NO_CRC` — `0` = GEM automatically appends 4-byte Ethernet CRC32 FCS. |
| | | `26` / `27` / `29` | Error flags written by hardware (`LATE_COL`, `AHB/AXI_EXHAUSTED`, `RETRY_LIMIT`). |
| | | `30` | `WRAP` — `1` on the **last** descriptor in the TX ring. |
| | | `31` | **`USED` (Ownership)** — Initialize ring entries to **`1`** (idle/software-owned). To transmit, write Word 0 & Word 2, then write Word 1 with **`USED = 0`** (`LAST = 1`, `LEN`), barrier, and pulse `NCR.TSTART = 1`. Hardware sets `USED = 1` on completion. |
| **Word 2** | `+0x08` | `[31:0]` | `buf_dma_hi` — Upper 32 bits of 64-bit TX buffer DMA address. |
| **Word 3** | `+0x0C` | `[31:0]` | `0` (reserved). |

### 4.3 Broadcom `BCM54213PE` PHY MDIO & RGMII Bring-Up `[STANDARD]` `[COMMUNITY-RE]` `[PROVISIONAL]`

- **Hardware Reset Pin (`[PROVISIONAL]`):** On Raspberry Pi 5, the BCM54213PE hardware reset line is wired to an RP1 GPIO pin (reported as RP1 GPIO `32` in Bank 1 `[PROVISIONAL: confirm exact `phy-reset-gpios` / `reset-gpios` from live DTB before toggling!]`). When booting after EEPROM network boot or normal init, check `PHYIDR1`/`PHYIDR2` over MDIO first — if valid (`0x600D` / `0x84A2` typical), the PHY is already out of reset! If MDIO returns `0xFFFF`, assert active-low reset for `>= 10 ms`, release high, and wait `>= 20 ms` before MDIO access.
- **Clause 22 MDIO Transaction (`MAN` at `+0x034`):**
  1. Enable `NCR.MPE = 1` and configure `NCFGR.CLK` so `MDC <= 2.5 MHz` (e.g., `/96` or `/128` for safe margin from RP1 `pclk`).
  2. Poll `NSR.IDLE` (bit 2) == `1`.
  3. Write `MAN`:
     - **Read:** `(0b01 << 30) | (0b10 << 28) | ((phy & 0x1F) << 23) | ((reg & 0x1F) << 18) | (0b10 << 16)`
     - **Write:** `(0b01 << 30) | (0b01 << 28) | ((phy & 0x1F) << 23) | ((reg & 0x1F) << 18) | (0b10 << 16) | (val & 0xFFFF)`
  4. Poll `NSR.IDLE == 1`; for reads, return `MAN & 0xFFFF`.
- **Standard IEEE 802.3 Clause 22 PHY Registers (`[STANDARD]`):**
  - `0x00` `BMCR`: Bit `15` Soft Reset (self-clearing), Bit `12` Auto-Negotiation Enable, Bit `9` Restart Auto-Negotiation.
  - `0x01` `BMSR`: Bit `2` Link Status (latch-low — **read twice** to get live state!), Bit `5` Auto-Negotiation Complete.
  - `0x02` / `0x03` `PHYIDR1` / `PHYIDR2`: Broadcom OUI / BCM54213PE ID (`0x600D` / `0x84Ax` `[COMMUNITY-RE]`).
  - `0x04` `ANAR` / `0x05` `ANLPAR`: 10/100BASE-TX capability advertisement & partner ability (bits `8:5`: 100FD/100HD/10FD/10HD).
  - `0x09` `GBCR` / `0x0A` `GBSR`: 1000BASE-T control (bit `9` advertise 1000FD) & status (bit `11` partner 1000FD, bit `10` partner 1000HD).
  - `0x19` Broadcom Auxiliary Status Summary (`AUXSR` `[COMMUNITY-RE]`): Bits `[10:8]` summarize resolved speed/duplex (`111`=1000FD, `110`=1000HD, `101`=100FD, `011`=100HD, `010`=10FD, `001`=10HD), Bit `2` = live link up.
- **RGMII Internal Delay (`rgmii-id`) via Broadcom Shadow Registers (`[COMMUNITY-RE]` `[PROVISIONAL]`):**
  - Pi 5 uses `rgmii-id` (both RXC and GTXCLK ~2 ns internal delays enabled inside BCM54213PE). Without internal delays, 1000 Mbps links suffer CRC errors even while 10/100 Mbps works.
  - **RXC Skew (`Reg 0x18`, Shadow `0x7` MISC_CTRL):** Write `0x7007` to `0x18` to select shadow 7 for read; read `v = reg(0x18)`; set bit `8` (`0x0100`, `RGMII_RXD_TO_RXC_SKEW`) and write `v | 0x8007` (bit 15 write-enable + shadow 7) back to `0x18` (`[COMMUNITY-RE]` `[PROVISIONAL: read current value on live Pi 5 first — EEPROM/strapping may already have RGMII-ID enabled!]`).
  - **GTXCLK Delay (`Reg 0x1C`, Shadow `0x03` CLK_CTRL):** Write `0x0C00` (`0x03 << 10`) to `0x1C` to select shadow 3 for read; read `v = reg(0x1C)`; set bit `9` (`0x0200`, `GTXCLK_EN`) and write `(v & 0x03FF) | 0x8C00` (bit 15 write-enable + shadow `0x03 << 10`) back to `0x1C` (`[COMMUNITY-RE]` `[PROVISIONAL]`).

### 4.4 Ring Initialization, Transmit & Receive Sequences `[VENDOR-DOC]` `[STANDARD]`

1. **MAC Quiesce & Reset:** Write `NCR = 0` (disable TX/RX), `IDR = 0xFFFF_FFFF` (mask all IRQs), clear `TSR = 0xFFFF_FFFF` and `RSR = 0xFFFF_FFFF`, read `ISR` to clear pending status.
2. **Program `DMACFG` & `NCFGR`:**
   - Read `DCFG6`; confirm bit `23` (`DAW64 == 1`).
   - Write `DMACFG = (1 << 30) | (1 << 24) | (32 << 16) | (1 << 10) | (0b11 << 8) | 0x10` (64-bit DMA, 2048-byte RX buffers, full TX/RX SRAM, INCR16 bursts, discard on no RX buffer).
   - Write `NCFGR`: `DRFCS (1<<17) | BIG (1<<8) | CLK (e.g., 5<<18) | DBW (1<<21)` plus resolved link speed/duplex (`GIGE | FD` for 1000FD; `SPD | FD` for 100FD; `FD` for 10FD).
   - Program MAC address: write `SA1B`, then `SA1T`.
3. **Allocate & Bind Rings (64-Bit RP1 DMA Addresses):**
   - Allocate RX ring (`N_RX`×16 B, e.g., 64 entries) + `N_RX`×2048 B RX buffers; populate each entry with `(buf_pa + 0x10_0000_0000)` (`USED = 0`, `WRAP = 1` on entry `N_RX - 1`).
   - Allocate TX ring (`N_TX`×16 B, e.g., 64 entries) + `N_TX`×2048 B TX buffers; initialize every entry with `USED = 1` (`WRAP = 1` on entry `N_TX - 1`).
   - Write `RBQPH = rx_ring_dma >> 32`, `RBQP = rx_ring_dma as u32`; `TBQPH = tx_ring_dma >> 32`, `TBQP = tx_ring_dma as u32`. (If `DCFG6` reports secondary queues `Q1..Qn`, point their base registers to a static 16-byte dummy descriptor with `USED = 1, WRAP = 1`.)
4. **Enable Link & Traffic:** Bring up PHY via MDIO, wait for link up, update `NCFGR` (`GIGE`/`SPD`/`FD`), enable desired IRQs in `IER` (`RCOMP | TCOMP | RXUBR | ROVR | HRESP`), and write `NCR = MPE | TXEN | RXEN`.
5. **Packet Transmit:**
   - Wait until `tx_ring[head].word1 & (1 << 31) != 0` (`USED == 1`).
   - Copy Ethernet frame (`len` bytes, no FCS) into `tx_buf[head]`; clean cache (`dc cvac` + `dsb sy`, or write via `NormalNcDma`).
   - Write `tx_ring[head].word0 = buf_dma_lo`, `word2 = buf_dma_hi`, `dsb ishst`, then `word1 = (len & 0x3FFF) | (1 << 15) | (if last_slot { 1 << 30 } else { 0 })` (`USED = 0`).
   - Issue `dsb sy` and write `NCR |= TSTART (1 << 9)` to start DMA; advance `head = (head + 1) % N_TX`.
6. **Packet Receive:**
   - Poll `rx_ring[tail].word0 & 1 != 0` (`USED == 1`, after `dsb ld` / invalidating descriptor if cacheable).
   - Check `word1` has `SOF | EOF` (`(1<<14) | (1<<15)`); extract `len = word1 & 0x1FFF`; invalidate `rx_buf[tail]` (`dc ivac` + `dsb sy`) and copy/process frame.
   - Re-arm descriptor: clear `word1 = 0`, `dsb ishst`, clear `USED = 0` in `word0` (preserving `buf_dma_lo` and `WRAP`), `dsb sy`; advance `tail = (tail + 1) % N_RX`.
   - If `RSR.BNA` (bit 0) or `RSR.OVR` (bit 2) is set, write W1C to `RSR` after replenishing descriptors.

---

## 5. RP1 Dual USB 3.0 xHCI Controllers (`0x1F_0020_0000` & `0x1F_0030_0000`) `[VENDOR-DOC]` `[STANDARD]` `[COMMUNITY-RE]`

### 5.1 Controller Topology & MMIO Bases `[VENDOR-DOC]` `[COMMUNITY-RE]`

RP1 integrates two independent **Synopsys DWC3 v3.30b** USB 3.0 Host Controllers conforming to **xHCI Specification v1.2**, giving each USB-A port pair dedicated SuperSpeed bandwidth:

| Instance | BAR1 Offset | Default Pi 5 CPU PA | Size | Root Ports | RP1 MSI-X `hwirq` (GIC SPI) |
| --- | ---: | ---: | ---: | --- | --- |
| **`USBH0`** | `+0x20_0000` | **`0x1F_0020_0000`** | `0x10_0000` (1 MiB) | 1× USB 2.0 + 1× USB 3.0 (SuperSpeed) | Main `30` (SPI `158`), Interrupters `31..34` (SPIs `159..162`) |
| **`USBH1`** | `+0x30_0000` | **`0x1F_0030_0000`** | `0x10_0000` (1 MiB) | 1× USB 2.0 + 1× USB 3.0 (SuperSpeed) | Main `35` (SPI `163`), Interrupters `36..39` (SPIs `164..167`) |

- **Board Mapping:** Together, `USBH0` and `USBH1` drive the Raspberry Pi 5's **2× USB 3.0 Type-A** (blue) and **2× USB 2.0 Type-A** (black) ports via internal USB 2.0 hubs / direct SuperSpeed lanes. (Note: the Pi 5's USB-C power/OTG port is wired to the BCM2712 SoC, not RP1.)

### 5.2 xHCI Register Conformance & MakepadOS `os/core/src/xhci/` Contract `[STANDARD]` `[COMMUNITY-RE]`

- **xHCI Capability Registers Start at `+0x0000`** within each 1 MiB controller window (`0x1F_0020_0000` / `0x1F_0030_0000`):
  - `CAPLENGTH` (`+0x00`, 8-bit) gives offset to Operational Registers (`USBCMD`, `USBSTS`, `CRCR`, `DCBAAP`, `CONFIG`, `PORTSC`).
  - `HCIVERSION` (`+0x02`, 16-bit): `0x0120` (xHCI 1.2).
  - `HCSPARAMS1` (`+0x04`): MaxSlots, MaxIntrs, MaxPorts.
  - `HCCPARAMS1` (`+0x10`): `AC64` (bit `0` = `1`, 64-bit addressing supported), `CSZ` (bit `2`, context size 32 B vs 64 B — always honor dynamically).
  - `DBOFF` (`+0x14`): Doorbell Array offset.
  - `RTSOFF` (`+0x18`): Runtime Registers offset (Interrupter `0` `IMAN`/`IMOD`/`ERSTSZ`/`ERSTBA`/`ERDP` at `RTSOFF + 0x20`).
- **Synopsys DWC3 Global Wrapper Registers (`+0xC100` within each 1 MiB window) `[COMMUNITY-RE]` `[PROVISIONAL]`:**
  - `GSBUSCFG0/1` (`+0xC100`/`+0xC104`), `GCTL` (`+0xC110`: `PRTCAPDIR[13:12] = 0b01` Host Mode), `GSTS` (`+0xC118`), `GSNPSID` (`+0xC120`: Synopsys Core ID `0x5533_330B` = DWC3 v3.30b `[PROVISIONAL]`), `GUSB2PHYCFG0` (`+0xC200`), `GUSB3PIPECTL0` (`+0xC2C0`).
- **CRITICAL RP1 DMA Offset Rule for xHCI (`os/core/src/xhci/`):**
  - Every 64-bit physical pointer handed to RP1 xHCI hardware MUST include the **`+0x10_0000_0000`** RP1 inbound DMA offset (Section 2):
    - `DCBAAP` and every Device Context pointer inside the DCBAA
    - `CRCR` (Command Ring pointer) and Link TRB targets
    - `ERSTBA`, every Event Ring Segment Base Address inside the ERST, and `ERDP`
    - Transfer Ring pointers in Endpoint Contexts (`TR Dequeue Pointer`) and every Transfer TRB `Data Buffer Pointer`
    - Scratchpad Buffer Array pointer (DCBAA[0]) and every Scratchpad Buffer page pointer!
  - All xHCI rings, contexts, and buffers MUST use `NormalNcDma` OR explicit `dc cvac` / `dc ivac` cache maintenance.

### 5.3 RP1 USB PHY, Host Mode, VBUS, Clock & Reset Notes `[VENDOR-DOC]` `[COMMUNITY-RE]` `[PROVISIONAL]`

- **EEPROM Pre-Initialization:** On Pi 5, the SPI EEPROM brings up RP1 clocks, releases the USB2/USB3 PHYs, and configures both DWC3 blocks in host-only mode (`dr_mode = "host"`). Standard xHCI reset (`USBCMD.HCRST = 1`, poll until `HCRST == 0` and `USBSTS.CNR == 0`) is sufficient for Day-1 bring-up without touching undocumented PHY registers (`[PROVISIONAL: verify `USBSTS.CNR == 0` and `GSNPSID` readback on cold SD boot where EEPROM did not probe USB!]`).
- **Hazard — Do NOT Assert DWC3 Device-Mode Global Soft Reset (`GCTL.CORESOFTRESET` / `DCTL.CSFTRST`):** Because RP1's DWC3 instances are wired strictly host-only, issuing device-mode soft resets can wedge PHY PIPE clocks and hang `USBSTS.CNR`. Use xHCI `USBCMD.HCRST` only (`[COMMUNITY-RE]`).
- **Interrupts & Polling Fallback:**
  - `USBH0` fires interrupter 0 on `RP1_INT_USBHOST0_0` (`hwirq 31`) or main line `30`; `USBH1` fires interrupter 0 on `RP1_INT_USBHOST1_0` (`hwirq 36`) or main line `35` (`[PROVISIONAL: confirm whether interrupter 0 routes to `30`/`35` or `31`/`36` on live Pi 5 by enabling all five vectors `30..34` / `35..39` and logging which GIC INTID fires on a `NOOP` Command TRB!]`).
  - Polling `USBSTS.EINT` (bit 3) + Event Ring CCS bit works completely independently of MSI-X during earliest bring-up and matches MakepadOS's bounded-poll bring-up pattern.
- **VBUS Power & Overcurrent:** Port power is enabled via xHCI `PORTSC.PP` (bit 9); RP1's `VBUSCTRL` (`hwirq 60`) monitors overcurrent faults. On Pi 5, USB-A current budget depends on USB-C PD negotiation (600 mA default on 3 A supplies vs 1.6 A on 5 A PD supplies, configured by EEPROM/PMIC).

---

## 6. RP1 Clocks, Resets, GPIO & `UART0` Minimal Bring-Up Facts `[VENDOR-DOC]` `[COMMUNITY-RE]`

### 6.1 Clocks & Resets (`CLOCKS_MAIN` at `BAR1 + 0x01_8000`) `[VENDOR-DOC]` `[PROVISIONAL]`

- **Reference Oscillator:** RP1 uses a dedicated **`50 MHz` crystal (`XOSC`)** feeding internal PLLs (`PLL_SYS`, `PLL_AUDIO`, `PLL_VIDEO`) and peripheral clock generators inside `CLOCKS_MAIN` (`0x1F_0001_8000`).
- **EEPROM State:** SPI EEPROM initializes `PLL_SYS`, core bus clocks, `clk_eth`, `clk_usb`, and `clk_uart` (`48 MHz` nominal, up to `100 MHz` max) during early RP1 bring-up. Day-1 Stage-B drivers should preserve EEPROM-configured PLLs/clocks and read live status rather than resetting `CLOCKS_MAIN` (`[PROVISIONAL: verify `clk_uart` and `clk_eth` enabled state on cold SD boot via `SYSINFO`/`CLOCKS_MAIN` readback]`).

### 6.2 RP1 GPIO (`IO_BANK0`, `SYS_RIO0`, `PADS_BANK0`) `[VENDOR-DOC]`

RP1 splits GPIO control across three distinct blocks (repeated for Banks 0, 1, and 2 at `+0x4000` stride; Bank 0 = pins `0..27` on the 40-pin header, Bank 1 = pins `28..33`, Bank 2 = pins `34..53`), all supporting atomic `+0x1000` XOR / `+0x2000` SET / `+0x3000` CLR aliases:

| Block | Bank 0 Offset (BAR1) | Key Registers |
| --- | ---: | --- |
| **`IO_BANK0`** | `+0x0D_0000` | Per-pin stride `0x08`: `GPIO<n>_STATUS` at `+0x000 + 8n` (live levels & IRQ flags); `GPIO<n>_CTRL` at `+0x004 + 8n` (`[4:0]` `FUNCSEL` — `5` = RIO software GPIO, `31` = null/disabled; `[13:12]` `OUTOVER`, `[15:14]` `OEOVER`). Bank raw IRQ status `INTR` at `+0x100`. |
| **`SYS_RIO0`** | `+0x0E_0000` | Direct bitmask per pin (`bit n` = pin `n` within bank): `RIO_OUT` (`+0x00`), `RIO_OE` (`+0x04`, `1` = output), `RIO_IN` (`+0x08`, RO input levels). Use `+0x2000` (SET) / `+0x3000` (CLR) aliases for atomic pin toggles! |
| **`PADS_BANK0`** | `+0x0F_0000` | `VOLTAGE_SELECT` (`+0x00`: `0` = 3.3 V, `1` = 1.8 V); per-pin pad control `GPIO<n>` at `+0x04 + 4n` (Bit `7` `OD` output disable, Bit `6` `IE` input enable, Bits `[5:4]` `DRIVE`, Bit `3` `PUE` pull-up, Bit `2` `PDE` pull-down, Bit `1` `SCHMITT`, Bit `0` `SLEWFAST`). |

- **Pin Bring-Up Sequence (Output Pin `n` in Bank `b`):** (1) Configure `PADS_BANK<b>` pin `n` (`IE=1, OD=0`); (2) Set desired initial level in `SYS_RIO<b>` `OUT` (via SET/CLR alias) **before** enabling output; (3) Set direction bit `n` in `SYS_RIO<b>` `OE` (SET alias); (4) Write `FUNCSEL = 5` (RIO) in `IO_BANK<b>` `GPIO<n>_CTRL`.

### 6.3 RP1 `UART0` (`BAR1 + 0x03_0000`) `[VENDOR-DOC]`

- **MMIO Base:** `0x1F_0003_0000` (size `0x1000`, ARM PrimeCell PL011 — identical register map to BCM2712 `UART10` in [rpi5-bcm2712-soc.md](rpi5-bcm2712-soc.md) Section 4.1).
- **Clock:** `clk_uart` = **`48,000,000 Hz`** (`48 MHz`; `115200` baud -> `IBRD = 26, FBRD = 3`).
- **Interrupt:** `RP1_INT_UART0` (`hwirq = 25`, GIC SPI `153`, INTID `185`, level-triggered -> `IACK_EN = 1`).
- **40-Pin Header Pins:** GPIO `14` (TXD0) and GPIO `15` (RXD0) in Bank 0, configured via `IO_BANK0` `FUNCSEL` (`[VENDOR-DOC]` — `FUNCSEL = 4` for UART0 on GPIO 14/15 `[PROVISIONAL: verify against RP1 Peripherals Datasheet GPIO function table on hardware]`).

---

## 7. Evidence & Hardware Verification Checklist

| Item | Tag | Live Verification Probe |
| --- | --- | --- |
| RP1 PCIe BAR0 / BAR1 / BAR2 addresses, sizes & MSI-X Table BIR/Offset | `[PROVISIONAL]` | Dump `01:00.0` PCIe config header + MSI-X capability (`Cap 0x11`) via `pcie2` `EXT_CFG`. |
| RP1 inbound DMA offset (`+0x10_0000_0000`) & coherency | `[PROVISIONAL]` | Verify `pcie2` `dma-ranges` + `RC_BAR2_CONFIG_LO/HI` + `UBUS_BAR2_CONFIG_REMAP`; run GEM loopback / xHCI `NOOP` TRB DMA test. |
| Cadence GEM `DCFG1..DCFG6`, `UR` RGMII bit & `ISR` clear semantics | `[PROVISIONAL]` | Dump `DCFG1..6`, `UR`, `NCFGR`, `DMACFG` at `0x1F_0010_0000` on entry. |
| BCM54213PE PHY address (`0x01`), reset GPIO pin & pre-boot RGMII-ID state | `[PROVISIONAL]` | Probe MDIO `PHYIDR1/2` (`0x02`/`0x03`) + read shadow `0x18` (7) and `0x1C` (3) before modifying; confirm `phy-reset-gpios` in live DTB. |
| RP1 xHCI `USBH0` / `USBH1` cold-boot clock/PHY readiness & exact interrupter `hwirq` | `[PROVISIONAL]` | Read `CAPLENGTH`, `HCIVERSION`, `HCSPARAMS1`, `HCCPARAMS1`, `GSNPSID` (`+0xC120`) on both `0x1F_0020_0000` and `0x1F_0030_0000`; fire `NOOP` Command TRB to confirm exact firing MSI-X vector (`30` vs `31`, `35` vs `36`) and `IACK_EN` behavior. |
| RP1 `UART0` `FUNCSEL` on GPIO 14/15 & `clk_uart` rate | `[PROVISIONAL]` | Read `CLOCKS_MAIN` UART divider and `IO_BANK0` `GPIO14/15_CTRL` if enabling header UART0. |
