# Apple M4 (`apple,t8132`, `J773gAP`) Broadcom `BCM4388C2` PCIe Bluetooth Hardware Specification

- **Target Silicon & Board:** Apple M4 (`apple,t8132`, `J773gAP` / `sakhalin` wireless module), Broadcom `BCM4388C2` PCIe Combo Function 1 (`14e4:5f72`)
- **Policy:** Clean-room Stage-A factual hardware specification per [`docs/legal/PROVENANCE-AND-CLEAN-ROOM.md`](../legal/PROVENANCE-AND-CLEAN-ROOM.md). Pure register offsets, bitfields, binary wire layouts, and protocol state machines; zero third-party source code or comments.
- **Provenance:** Derived from owned M4 `t8132` live ADT and kernel interface tables, PCIe / Bluetooth HCI specifications, and public Linux hardware documentation (`t8132` PCIe/SMC/DART and Broadcom PCIe Converged IPC).

---

## 1. M4 `amfm` / `pci-bridge0` Power, Clocks, Reset & PCIe Bring-Up (`t8132`, `J773gAP`)

### 1.1 Power Rail (`SMC` `'gP13'`), GPIOs, PMGR & `spmi-wifibt`

The `BCM4388` Wi-Fi (fn 0) + Bluetooth (fn 1) module sits behind `/arm-io/apcie/pci-bridge0` (`apcie-port = 0`, Bus `1`, Device `0`).

| Resource | ADT Path / Property | Exact Hardware Parameters | Required for BT Bring-Up? |
|---|---|---|---|
| **Module `REG_ON` power rail** | `/amfm/function-reg_on` | SMC RTKit key `'gP13'` (`0x6750_3133`, `smc_gpio 19`, active-high). ADT `pKW4` template word is `0x0080_0000`. Assert HIGH: write 4-byte LE `[0x01, 0x00, 0x80, 0x00]` (`0x0080_0001`, `CMD_ACTION | BIT(23) | 1`); equivalently SMC `CMD_OUTPUT` (`1 << 24`) write `[0x01, 0x00, 0x00, 0x01]` (`0x0100_0001` LE). Deassert LOW: `[0x00, 0x00, 0x80, 0x00]` (`0x0080_0000`) or `[0x00, 0x00, 0x00, 0x01]` (`0x0100_0000`). | **Yes (mandatory)** |
| **Power-on settling delay** | `/arm-io/bluetooth/bootstrap-delay` | `100` ms (`0x64`), matching PCIe CEM `Tpvperl >= 100 ms`. | **Yes (mandatory)** |
| **`PERST#` GPIO** | `/arm-io/apcie/pci-bridge0/function-perst` | `gpio0` pin `0xa3` (`163`), active-low (`0` = asserted, `1` = deasserted). | **Yes (mandatory)** |
| **`CLKREQ#` GPIO** | `/arm-io/apcie/pci-bridge0/function-clkreq` | `gpio0` pin `0xa0` (`160`), pin-mux function `2` (open-drain/input per `pcie_pins`). | **Yes (mandatory)** |
| **`apcie` PMGR power/clock gates** | `/arm-io/apcie` `power-gates` / `clock-gates` | PMGR device IDs `[0x17b, 0x17c, 0x17d, 0x17e, 0x17f, 0x97]` (`apcie_gp`, `apcie_phy_sw`, etc.). | **Yes (mandatory)** |
| **`apcie` AXI idle permission** | `/arm-io/apcie` `reg[4]` (`0x4_9600_0000`) | Offset `0x108` (`AXI_IDLE_CTRL`): set `BIT(0)` (`AXI_IDLE_ENABLE`) on `t8132` internal PCIe controller and verify readback. | **Yes (recommended)** |
| **`spmi-wifibt`** | `/arm-io/aop-spmi0/spmi-wifibt` (`reg = [0xe, 0x3]`) | Companion PMU SPMI child checked by macOS only for optional PMU/LPM boot-state properties (`IOPMUBootLPMFWOK`/`IOPMUBootLPMCtrl`). | **No** (`'gP13'` + `apcie` PMGR + `PERST#`/`CLKREQ#` alone powers and trains `BCM4388` cleanly on `t8132`). |

**Bring-Up Ordering for `pci-bridge0` (`port 0`):**
1. Power on `/arm-io/apcie` PMGR domains and initialize the `t8132` `apcie` PHY/RC apertures (note: on `t8132`, `APCIE_PHY_CTRL` (`phy_base + 0x000`) reset release bit is **`BIT(4)`**, not `BIT(7)` as on `t8103`/`t6020`).
2. Configure `gpio0` pin `0xa0` (`CLKREQ#`, func 2) and drive `gpio0` pin `0xa3` (`PERST#`) **LOW** (asserted).
3. Assert SMC `'gP13'` HIGH (`[0x01, 0x00, 0x80, 0x00]`).
4. Enable `PORT_APPCLK` (`port_base + 0x800`, `BIT(0)`) and bring up port-0 refclk (`phy0 + 0x000`: set `BIT(0)` wait `BIT(2)`, set `BIT(1)` wait `BIT(3)`, set `BIT(9) | BIT(10)`).
5. Wait **`100 ms`** (`bootstrap-delay` / `Tpvperl`; exceeds `t-refclk-to-perst = 100 us`).
6. Set `PORT_T602X_PERST` (`port_base + 0x82c`) `BIT(0) = 1` (`PORT_PERST_OFF`) and drive `gpio0` pin `0xa3` (`PERST#`) **HIGH** (deasserted).
7. Wait **`100 ms`** (`perst-to-config = 100` ms) and poll `PORT_STATUS` (`port_base + 0x804`) `BIT(0)` (`READY`, timeout 250 ms).
8. Clamp root-port link speed to ADT `maximum-link-speed = 2` (**Gen2, 5.0 GT/s**; NOT Gen4): set DBI write-enable (`ecam_rp + 0x8bc |= BIT(0)`), set `PCIE_LNKCAP.SLS` (`+0x7c [3:0]`) = `2`, `PCIE_LNKCAP2.SLS` (`+0x9c [6:1]`) = `0x3`, `PCIE_LNKCTL2.TLS` (`+0xa0 [3:0]`) = `2`, clear DBI write-enable.
9. Clear `PORT_APPCLK_CGDIS` (`BIT(8)`), enable `PHY_LANE_CFG_REFCLKCGEN` (`BIT(30) | BIT(31)`), start LTSSM (`PORT_LTSSMCTL` `port_base + 0x080 |= BIT(0)`), and poll `PORT_LINKSTS` (`port_base + 0x208`) `BIT(0)` (`UP`).
10. Keep ASPM (`PCI_EXP_LNKCTL [1:0] = 0`) and L1 Substates (`L1PM`) disabled on both root port `00:00.0` and `BCM4388` fn 1 `01:00.1` during bring-up.

### 1.2 `t8132` Port-0 Register Layout & `dart-apcie0` / `PORT_RID2SID` Invariants

On `t8132`, the internal `apcie` controller (`0x4_9400_0000` RC, `0x4_9002_8000` port 0, `0x4_9702_0000` phy 0, `0x1c_b000_0000` ECAM) uses the **`t602x` port register offsets**:

| Port-0 Offset (from `0x4_9002_8000`) | Register | Exact Layout / Notes |
|---:|---|---|
| `0x0080` | `PORT_LTSSMCTL` | `BIT(0)` = `START` |
| `0x0100` / `0x0104` | `PORT_INTSTAT` / `PORT_INTMSK` | Mask all (`0xffff_ffff`) for polled mode; W1C `PORT_INTSTAT` |
| `0x0124` | `PORT_MSICFG` | `BIT(0)` = `EN` |
| `0x016c` / `0x0170` | `PORT_T602X_MSIADDR` / `_HI` | 64-bit MSI doorbell address (convention: `0x0000_0000_ffff_f000`) |
| `0x0208` | `PORT_LINKSTS` | `BIT(0)` = `UP`, `BIT(2)` = `BUSY` |
| `0x0800` / `0x0804` | `PORT_APPCLK` / `PORT_STATUS` | `BIT(0)` = `EN` / `READY`; `BIT(8)` = `CGDIS` |
| `0x082c` | `PORT_T602X_PERST` | `BIT(0)` = `PERST_OFF` (`1` = deasserted) |
| **`0x3000 + 4 * slot`** | **`PORT_T602X_RID2SID[slot]`** | `BIT(31)` = `VALID`, **`[19:16]` = 4-bit DART SID (`1..15`)**, `[15:0]` = `RID = (bus << 8) \| (dev << 3) \| func` |
| **`0x3800 + 4 * vec`** | **`PORT_T602X_MSIMAP[vec]`** | `BIT(31)` = `ENABLE`, `[7:0]` = target MSI vector (`0..31`) |

**Critical `dart-apcie0` & `RID2SID` Constraints (`t8132`):**
- **Hardware base:** `dart-apcie0` (`dart,t8110`, 16 KiB pages, `sid-count = 19`, `dart-ungang-shared-ps = 1`) at `0x4_9000_0000` (size `0x20000`).
- **SID `0` is FORBIDDEN in `PORT_T602X_RID2SID`:** `t8132` requires `(sid != 0) || !valid`. Use **`sid = 1`** (matching `t8132-j773g` DT `iommu-map = <0x100 &pcie0_dart 1 1>`) for fn 1 `RID = (bus << 8) | 1` (typically `0x0101`), or `sid = 1` for fn 0 and `sid = 2` for fn 1.
- **Do NOT use ADT `sid = [0x10, 0x11, 0x12]` in `PORT_T602X_RID2SID`:** Those streams (`16` = `bypass-16`, `17` = `apcie-piodma-sid`, `18` = `bypass-18`) are internal controller/PIO-DMA/bypass streams outside the 4-bit `[19:16]` `RID2SID` field (writing `0x10` truncates to SID `0` and faults).
- **Clear stale `RID2SID` slots:** At init, probe and zero all writable `PORT_T602X_RID2SID[0..N]` slots (write `0xbad1d`, readback; stop on RAZ/WI) before installing the fn 1 entry `0x8000_0000 | (sid << 16) | rid` (verify readback).
- **32-bit DMA window constraint vs ADT `vm-base = 0x100_0010_0000`:**
  - `BCM4388` only issues DMA within a single window whose size is `<= 0xffff_fe00` (aligned down to `0x200` bytes), configured via `BAR0_HOST_WINDOW_{LO,HI,SIZE}` (for firmware load) and `BAR2_RTI_WINDOW_{LO,HI,SIZE}` (for RTI runtime IPC).
  - **Option A (Low 32-bit IOVA window, proven on Linux `t8132`):** Map all `dart-apcie0` SID `1` DMA buffers in `[0x0010_0000, 0x3ff0_0000)` (excluding `0xffff_f000` MSI doorbell) and program `WINDOW_LO = 0x0000_0000`, `WINDOW_HI = 0x0000_0000`, `WINDOW_SIZE = 0xffff_fe00`.
  - **Option B (ADT 64-bit `vm-base` window, matching macOS):** Map all `dart-apcie0` SID `1` DMA buffers in `[0x100_0010_0000, 0x100_3ff0_0000)` (`vm-size = 0x3fe0_0000 <= 0xffff_fe00`) and program `WINDOW_LO = 0x0010_0000`, `WINDOW_HI = 0x0000_0100`, `WINDOW_SIZE = 0x3fe0_0000`. All ring/context/payload/FW IOVAs must fall inside `[window_base, window_base + window_size)`.

### 1.3 Fn 1 (Bluetooth) Independence from Fn 0 (Wi-Fi)

- **Fully independent:** `BCM4388` fn 1 (`14e4:5f72`) boots, loads Bluetooth firmware, initializes Converged IPC RTI, and runs full HCI/ACL/LE/HID **without ever loading fn 0 Wi-Fi firmware** or touching fn 0 BARs.
- **Shared resources & reset caveats:**
  - Only the module power rail (`'gP13'`) and PCIe link (`PERST#` / `pci-bridge0`) are shared.
  - **Mandatory post-FLR delay:** After issuing PCIe Function Level Reset (FLR) on fn 1, the host **MUST wait `100 ms`** (hardware minimum ~`50 ms`) before accessing any BAR0/BAR2 register; earlier MMIO access crashes the controller.
  - Do not run concurrent FLRs on fn 0 and fn 1 simultaneously.
  - `BCM4388` does **not** retain Bluetooth firmware across D3 / power-loss (`reinit_on_resume = true`); after any power cycle or D3 transition, repeat FLR -> 100 ms wait -> PCI config -> firmware boot -> RTI init -> ring creation -> HCI setup.

### 1.4 Clean Kexec / Reboot Teardown Order

To leave `BCM4388` in a clean `bootstage == 0` state for a warm kexec or next OS:
1. Destroy transfer rings in reverse order (`6, 5, 4, 3, 2, 1`), then completion rings (`4, 3, 2, 1`) over Control ring `0`.
2. Quiesce device: write `3` (`QUIESCE`) to `BAR0 + 0x150` (`SLEEP_CONTROL`), or issue PCIe FLR on fn 1.
3. Clear PCI Command `BUS_MASTER` (`BIT(2)`) and `MEM_SPACE` (`BIT(1)`) on fn 1.
4. Zero fn 1's `PORT_T602X_RID2SID` slot, disable the `dart-apcie0` stream, and flush DART TLB.
5. Assert `PERST#` (`gpio0` pin `0xa3` LOW, clear `PORT_T602X_PERST` `BIT(0)`), clear `PORT_APPCLK` `BIT(0)`, clear `APCIE_PHY_CTRL` `BIT(4)`, `BIT(1)`, `BIT(0)`.
6. Deassert SMC `'gP13'` LOW (`[0x00, 0x00, 0x80, 0x00]` via `pKW4`, or `[0x00, 0x00, 0x00, 0x01]` via `CMD_OUTPUT`) so the chip fully power-cycles before the next boot.

---

## 2. `BCM4388C2` PCIe Bluetooth Hardware Interface & Converged IPC Protocol

### 2.1 PCI Identification, BARs & Mandatory PCI Config Writes

| Parameter | Exact Value for `BCM4388C2` Function 1 |
|---|---|
| **PCI Location** | Behind `pci-bridge0` (`00:00.0`), secondary bus `1`, `01:00.1` (`RID = 0x0101`) |
| **Vendor ID : Device ID** | **`0x14E4 : 0x5F72`** (fn 0 Wi-Fi is `0x14E4 : 0x4434`) |
| **Class Code** | `0x0280xx` (`PCI_CLASS_NETWORK_OTHER = 0x0280`) |
| **BAR0** | 64-bit MMIO at PCI config `0x10`/`0x14` (register + backplane window + OTP) |
| **BAR2** | 64-bit MMIO at PCI config `0x18`/`0x1c` (TCM / bootstage / RTI variables; `>= 0x401000` B aperture; always size-probe via `0xffff_ffff` readback and align the assigned PCI address to the probed BAR2 size — e.g., if BAR2 is `32 MiB`, `0x8300_0000` silently truncates bit 24 to `0x8200_0000`, colliding with BAR0 and offsetting BAR2 reads by `+16 MiB` into unmapped backplane!) |
| **PCI Command (`0x04`)** | Enable `MEM_SPACE` (`BIT(1)`), `BUS_MASTER` (`BIT(2)`), and set `INTX_DISABLE` (`BIT(10)`) |

**Cold Boot vs PCIe FLR Subsystem-Reset Sequence (`BCM4388`):**
- **Cold boot (`gP13` + `PERST#`):** PCIe FLR is **not** required on a fresh power-on when ADT `bt-hold-flr` is absent (absent on `t8132`). Proceed directly after link-up + BAR assignment + `CMD |= 0x406` to the `0x80..0x88` window writes below.
- **When PCIe FLR IS issued (reset / recovery):** PCIe config recovery (`deviceID != 0xffff`) completes **before** the BT subsystem behind `BAR2` exits internal reset (`cfg(0x88) BIT(13) == 1`); accessing `BAR2` while `BIT(13) == 1` returns a PCIe Completer Abort / Unsupported Request (`Data Abort` + `SError`) even while `BAR0` (PCIe wrap / OTP) already answers. Required FLR release sequence:
  1. Set `PCIe Device Control` (`cap_off + 0x08`) `|= BIT(15)` (Initiate FLR); sleep `55 ms`; poll `deviceID` (`cfg + 0x02`) every `10 ms` until `!= 0xffff`.
  2. Clear `PCIe Device Control &= ~BIT(15)` (`0x7fff`).
  3. Poll `cfg(0x88)` (`SUBSYSTEM_CTRL` / `ssResetStatus`) every `10 ms` (up to `500 ms`) until **`BIT(13) == 0`**.
  4. Sleep an additional **`25 ms`**, then restore `BAR0`/`BAR2`/`CMD` and re-run the `0x80..0x88` window writes below.
  5. Optional post-FLR interrupt hygiene: if `cfg(0x88) & BIT(15) != 0`, write `0` to `BAR0 + 0x6c14` (clears PCIe wrap interrupt mask; does not gate `BAR2`).
- **No pre-boot `BAR0 + 0x150` (`SLEEP_CONTROL`) or `01:00.0` (Wi-Fi fn 0) writes** are required before the first read of `BAR2 + 0x400454` (`BOOTSTAGE`).

**Mandatory PCI Config Sequence (after BAR assignment + `MEM|BM` enable, BEFORE any BAR0/BAR2 access):**

| PCI Config Offset | Register Name | Exact 32-bit Write for `BCM4388` |
|---:|---|---|
| `0x80` | `BAR0_WINDOW1` | `0x1800_2000` |
| `0x70` | `BAR0_WINDOW2` | `0x1810_9000` |
| `0x74` | `BAR0_CORE2_WINDOW1` | `0x1801_1000` |
| `0x78` | `BAR0_CORE2_WINDOW2` | `0x1810_6000` *(mandatory on BCM4378/4387/4388)* |
| `0x84` | `BAR2_WINDOW` | `0x1900_0000` |
| `0x88` | `SUBSYSTEM_CTRL` | RMW: `val \|= BIT(16)` *(do **NOT** clear `BIT(19)` on BCM4388; clearing `BIT(19)` is BCM4387-only)* |

### 2.2 Exact BAR0 & BAR2 Register Map (`BCM4388`)

> **CRITICAL `BCM4388` OFFSET SHIFT:** Compared to `BCM4377`/`4378`/`4387` (whose BAR2 variables start at `0x200450`), **`BCM4388` shifts EVERY BAR2 variable offset by `+0x200000` -> `0x400450..0x40049c`**, and moves the BAR0 OTP window to **`0x415c`**!

#### BAR0 Registers (32-bit LE MMIO except OTP bytes)

| BAR0 Offset | Name | Access | Bitfields / Semantics |
|---:|---|---|---|
| `0x0140` | `BAR0_FW_DOORBELL` | WO | Write `0` after programming `FW_LO`/`FW_HI`/`FW_SIZE` to start ROM firmware DMA & boot |
| `0x0144` | `BAR0_RTI_CONTROL` | WO | Write `1` to enter RTI state 1 (window/context setup); write `2` to enter RTI state 2 (IPC active) |
| `0x0150` | `BAR0_SLEEP_CONTROL` | WO | `0` = `UNQUIESCE`, `2` = `AWAKE` (**MUST write `2` before every H2D head advance + doorbell!**), `3` = `QUIESCE` |
| `0x0174` | `BAR0_DOORBELL` | WO | `[31:16]` = new ring head `u16`; `[15:8]` = doorbell index `u8`; `BIT(5)` = `RING` (`1`). All other bits `0`. |
| `0x0590` | `BAR0_HOST_WINDOW_LO` | WO | Low 32 bits of boot DMA window base IOVA |
| `0x0594` | `BAR0_HOST_WINDOW_HI` | WO | High 32 bits of boot DMA window base IOVA |
| `0x0598` | `BAR0_HOST_WINDOW_SIZE` | WO | Boot DMA window size in bytes (`<= 0xffff_fe00`, aligned down to `0x200`) |
| `0x415c..0x423b` | `BAR0_OTP` (`0xe0` B) | RO (8-bit) | Broadcom OTP CIS/SYS_VENDOR TLV region (`BCM4388`-specific base `0x415c`) |

*Interrupt status/mask registers:* None are read or cleared in BAR0. State transitions (`BOOTSTAGE`, `RTI_STATUS`) are read from BAR2 and packet completions are read from DMA `ring_state`.

#### BAR2 Registers (`BCM4388`: base offset `+0x200000` already included)

| BAR2 Offset (`BCM4388`) | Name | Access | Semantics |
|---:|---|---|---|
| `0x400454` | `BAR2_BOOTSTAGE` | RO | `0` = waiting for firmware; `2` = firmware booted & ready for RTI; `3` = RTI entered |
| `0x40045c` | `BAR2_RTI_STATUS` | RO | `0` = idle; `1` = ready for RTI window + context address; `2` = Control ring active; `> 2` = error |
| `0x400478` | `BAR2_FW_LO` | WO | Low 32 bits of firmware `.bin` DMA buffer IOVA |
| `0x40047c` | `BAR2_FW_HI` | WO | High 32 bits of firmware `.bin` DMA buffer IOVA |
| `0x400480` | `BAR2_FW_SIZE` | WO | Firmware `.bin` byte length |
| `0x40048c` | `BAR2_CONTEXT_ADDR_LO` | WO | Low 32 bits of Converged IPC Context struct IOVA |
| **`0x400490`** | **`BAR2_CONTEXT_ADDR_HI`** | WO | **High 32 bits of Converged IPC Context struct IOVA** *(contiguous with `0x40048c` — NOT `0x400450`!)* |
| `0x400494` | `BAR2_RTI_WINDOW_LO` | WO | Low 32 bits of runtime RTI DMA window base IOVA |
| `0x400498` | `BAR2_RTI_WINDOW_HI` | WO | High 32 bits of runtime RTI DMA window base IOVA |
| `0x40049c` | `BAR2_RTI_WINDOW_SIZE` | WO | Runtime RTI DMA window size in bytes (`<= 0xffff_fe00`, aligned down to `0x200`) |

#### Chip Family Comparison (`BCM4377` vs `4378` vs `4387` vs `4388`)

| Parameter | `BCM4377` (`5fa0`) | `BCM4378` (`5f69`) | `BCM4387` (`5f71`) | **`BCM4388` (`5f72`)** |
|---|---:|---:|---:|---:|
| `otp_offset` (BAR0) | `0x4120` | `0x4120` | `0x413c` | **`0x415c`** |
| `bar2_offset` delta | `0x0` | `0x0` | `0x0` | **`+0x200000`** |
| `BAR0_WINDOW1` (`0x80`) | `0x1800_b000` | `0x1800_2000` | `0x1800_2000` | **`0x1800_2000`** |
| `BAR0_WINDOW2` (`0x70`) | `0x1810_c000` | `0x1810_a000` | `0x1810_9000` | **`0x1810_9000`** |
| `BAR0_CORE2_WINDOW2` (`0x78`) | *(unused)* | `0x1810_7000` | `0x1810_6000` | **`0x1810_6000`** |
| Clear `SUBSYSTEM_CTRL` bit 19 | No | No | Yes | **No** (set bit 16 only) |
| Disable ASPM erratum | Yes | No | No | No *(still disable during bring-up)* |
| `reinit_on_resume` | No | No | No | **Yes** |
| Calibration HCI opcode | *(none)* | `0xFD97` (step-dep) | `0xFD97` (step-dep) | **`0xFD97`** (beamforming only, if present) |
| PTB HCI opcode | `0xFD98` (single) | `0xFE0D` (chunked) | `0xFE0D` (chunked) | **`0xFE0D`** (chunked `0xcf` B) |

### 2.3 Firmware Download & RTI Boot Handshake

1. **`.bin` format:** Broadcom/Apple PCIe firmware `.bin` (e.g., `621,805` B AMKOR or `621,771` B USI for `BCM4388C2` `Sakhalin`) is a self-describing headered container (32-bit LE header fields including version `0x020a_0002`, section table, and embedded payload). Copy the **entire `.bin` file verbatim** into contiguous DART-mapped DMA memory (`fw_iova`, clean cache / `dsb sy`). Do not strip or modify the header.
2. **Pre-boot check:** Read `BAR2 + 0x400454` (`BOOTSTAGE`) and `BAR2 + 0x40045c` (`RTI_STATUS`). Both **must be `0`**.
3. **Program boot DMA window & firmware descriptor:**
   - Write `BAR0 + 0x590` = `lo32(win_base)`, `BAR0 + 0x594` = `hi32(win_base)`, `BAR0 + 0x598` = `win_size` (e.g. `0, 0, 0xffff_fe00` for low-32b DART, or `0x0010_0000, 0x100, 0x3fe0_0000` for ADT `vm-base`).
   - Write `BAR2 + 0x400478` = `lo32(fw_iova)`, `BAR2 + 0x40047c` = `hi32(fw_iova)`, `BAR2 + 0x400480` = `fw_len`.
   - Write `BAR0 + 0x140` (`FW_DOORBELL`) = `0`.
4. **Wait for firmware boot (`timeout = 5000 ms`):** Poll `BAR2 + 0x400454` (`BOOTSTAGE`) until it transitions **`0 -> 2`**. The firmware DMA buffer may be freed once `BOOTSTAGE == 2`.
5. **RTI Stage 1 (`timeout = 1000 ms`):**
   - Write `BAR0 + 0x144` (`RTI_CONTROL`) = `1`.
   - Poll `BAR2 + 0x40045c` (`RTI_STATUS`) until it transitions **`0 -> 1`** (values `> 2` indicate fatal RTI error).
6. **RTI Stage 2 (`timeout = 1000 ms`):**
   - Program runtime DMA window: `BAR2 + 0x400494` = `lo32(win_base)`, `BAR2 + 0x400498` = `hi32(win_base)`, `BAR2 + 0x40049c` = `win_size`.
   - Program Converged IPC Context pointer (already zeroed & populated in coherent DMA RAM, `dsb sy` flushed): `BAR2 + 0x40048c` (`CONTEXT_ADDR_LO`) = `lo32(ctx_iova)`, **`BAR2 + 0x400490` (`CONTEXT_ADDR_HI`)** = `hi32(ctx_iova)`.
   - Write `BAR0 + 0x144` (`RTI_CONTROL`) = `2`.
   - Poll `BAR2 + 0x40045c` (`RTI_STATUS`) until it transitions **`1 -> 2`**.
7. **Control ring active:** Completion ring `0` (`control_ack_ring`) and Transfer ring `0` (`control_h2d_ring`) are now live. Proceed to create the HCI/ACL/SCO completion and transfer rings via Control ring `0`.

### 2.4 Converged IPC Shared-Memory Binary Layout (All Little-Endian, Packed)

All DMA structures must reside inside the configured RTI DMA window (`<= 0xffff_fe00` bytes). Align all DMA allocations to at least 64 bytes (or 16 KiB pages).

#### A. Converged IPC Context Struct (`0x68` = 104 bytes)

| Offset | Width | Field | Required Value |
|---:|---:|---|---|
| `+0x00` | `u16` | `version` | **`1`** *(wire value is `1`, even though some docs say v2)* |
| `+0x02` | `u16` | `size` | **`0x0068`** (`104`) |
| `+0x04` | `u32` | `enabled_caps` | **`0x0000_0002`** |
| `+0x08` | `u64` | `peripheral_info_addr` | IOVA of a zeroed **`0x20`-byte** writable DMA buffer (device writes opaque info; MUST be valid) |
| `+0x10` | `u64` | `completion_ring_heads_addr` | `ring_state_iova + 0x00` |
| `+0x18` | `u64` | `xfer_ring_tails_addr` | `ring_state_iova + 0x2a` |
| `+0x20` | `u64` | `completion_ring_tails_addr` | `ring_state_iova + 0x0c` |
| `+0x28` | `u64` | `xfer_ring_heads_addr` | `ring_state_iova + 0x18` |
| `+0x30` | `u16` | `n_completion_rings` | **`6`** *(hardcoded by firmware — do NOT change)* |
| `+0x32` | `u16` | `n_xfer_rings` | **`9`** *(hardcoded by firmware — do NOT change)* |
| `+0x34` | `u64` | `control_completion_ring_addr` | IOVA of Completion Ring `0` (`32 * 0x10 = 0x200` B) |
| `+0x3c` | `u64` | `control_xfer_ring_addr` | IOVA of Transfer Ring `0` (`128 * (0x10 + 0x34) = 0x2200` B) |
| `+0x44` | `u16` | `control_xfer_ring_n_entries` | `128` |
| `+0x46` | `u16` | `control_completion_ring_n_entries` | `32` |
| `+0x48` | `u16` | `control_xfer_ring_doorbell` | `0` |
| `+0x4a` | `u16` | `control_completion_ring_doorbell` | **`0xffff`** |
| `+0x4c` | `u16` | `control_xfer_ring_msi` | `0` |
| `+0x4e` | `u16` | `control_completion_ring_msi` | `0` |
| `+0x50` | `u8` | `control_xfer_ring_header_size` | `0` (in 32-bit words) |
| `+0x51` | `u8` | `control_xfer_ring_footer_size` | **`13`** (`0x34 / 4`, in 32-bit words) |
| `+0x52` | `u8` | `control_completion_ring_header_size` | `0` |
| `+0x53` | `u8` | `control_completion_ring_footer_size` | `0` |
| `+0x54` | `u16[2]` | `reserved0`, `reserved1` | `0, 0` |
| `+0x58` | `u64` | `scratch_pad` | `0` |
| `+0x60` | `u32` | `scratch_pad_size` | `0` |
| `+0x64` | `u32` | `reserved3` | `0` |

#### B. Shared Ring State Struct (`0x3c` = 60 bytes, zero-initialized)

| Offset | Array | Size | Producer (Writer) | Consumer (Reader) |
|---:|---|---:|---|---|
| `+0x00` | `completion_ring_head[6]` (`u16` LE) | 12 B | **Device (FW)** | **Host** (poll with `dmb ishld`) |
| `+0x0c` | `completion_ring_tail[6]` (`u16` LE) | 12 B | **Host** | **Device (FW)** |
| `+0x18` | `xfer_ring_head[9]` (`u16` LE) | 18 B | **Host** (followed by doorbell) | **Device (FW)** |
| `+0x2a` | `xfer_ring_tail[9]` (`u16` LE) | 18 B | **Device (FW)** | **Host** (full check: `(head + 1) % n == tail`) |

*Terminology note:* `head` is always the **producer write index** and `tail` is always the **consumer read index** (`ring` is empty when `tail == head`).

#### C. Transfer Ring Entry (`0x10` = 16 bytes) & Inline Footer

Each slot in a non-virtual transfer ring has stride `0x10 + payload_size` (where `payload_size` is 4-byte aligned, `<= 4 * 0xff = 1020` B).

| Offset | Width | Field | Semantics |
|---:|---:|---|---|
| `+0x00` | `u8` | `flags` | `BIT(0)` (`0x01`) = `PAYLOAD_MAPPED` (DMA IOVA in `+0x04`); `BIT(1)` (`0x02`) = `PAYLOAD_IN_FOOTER` (inline bytes immediately at `entry + 0x10`) |
| `+0x01` | `u16` | `len` | Payload length in bytes (for `d2h_buffers_only` rings, buffer capacity `mapped_payload_size`) |
| `+0x03` | `u8` | `reserved0` | `0` |
| `+0x04` | `u64` | `payload_iova` | 64-bit IOVA when `PAYLOAD_MAPPED`, else `0` |
| `+0x0c` | `u16` | `id` | `[15:8]` = `generation` (`u8`, incremented on ring create); `[7:0]` = `msgid` (`0..n_entries-1`) |
| `+0x0e` | `u8[2]` | `reserved1` | `0, 0` |

#### D. Completion Ring Entry (`0x10` = 16 bytes) & Inline Footer

Each slot in a completion ring has stride `0x10 + payload_size`.

| Offset | Width | Field | Semantics |
|---:|---:|---|---|
| `+0x00` | `u8` | `flags` | `BIT(0)` = `PAYLOAD_MAPPED` (payload sits in `xfer_ring.payloads[msgid * mapped_payload_size]`); `BIT(1)` = `PAYLOAD_IN_FOOTER` (payload sits inline at `entry + 0x10`) |
| `+0x01` | `u8` | `reserved0` | — |
| `+0x02` | `u16` | `ring_id` | Source transfer ring ID (`0..6`) that triggered this ACK or D2H event |
| `+0x04` | `u16` | `msg_id` | `[15:8]` = `generation`, `[7:0]` = `msgid` echoed from transfer ring entry |
| `+0x06` | `u32` | `len` | Valid payload length in bytes |
| `+0x0a` | `u8[6]` | `reserved1` | — |

#### E. Control Ring Messages (`0x34` = 52 bytes each, sent inline on Transfer Ring `0`, ACKed on Completion Ring `0`)

- **Opcodes (`+0x00 u8 msg_type`):** `1` = `CREATE_XFER_RING`, `2` = `CREATE_COMPLETION_RING`, `3` = `DESTROY_XFER_RING`, `4` = `DESTROY_COMPLETION_RING`.

**`CREATE_COMPLETION_RING` (`msg_type = 2`, `0x34` B):**

| Offset | Width | Field | Value |
|---:|---:|---|---|
| `+0x00` | `u8` | `msg_type` | `2` |
| `+0x01` | `u8` | `header_size` | `0` (in `u32` words) |
| `+0x02` | `u8` | `footer_size` | `payload_size / 4` (in `u32` words) |
| `+0x03` | `u8` | `reserved0` | `0` |
| `+0x04` | `u16` | `id` | Completion ring ID (`1..4`) |
| `+0x06` | `u16` | `id_again` | Same completion ring ID (`1..4`) |
| `+0x08` | `u64` | `ring_iova` | Zeroed completion ring buffer IOVA |
| `+0x10` | `u16` | `n_elements` | Entry count (`128` or `256`) |
| `+0x12` | `u32` | `unk` | **`0xffff_ffff`** |
| `+0x16` | `u8[6]` | `reserved1` | `0` |
| `+0x1c` | `u16` | `msi` | `0` |
| `+0x1e` | `u16` | `intmod_delay` | `1000` (rings `1, 2`) or `0` (rings `3, 4`) |
| `+0x20` | `u32` | `intmod_bytes` | **`0xffff_ffff`** |
| `+0x24` | `u8[16]` | `reserved2..4` | `0` |

**`CREATE_XFER_RING` (`msg_type = 1`, `0x34` B):**

| Offset | Width | Field | Value |
|---:|---:|---|---|
| `+0x00` | `u8` | `msg_type` | `1` |
| `+0x01` | `u8` | `header_size` | `0` |
| `+0x02` | `u8` | `footer_size` | `payload_size / 4` (`0` for virtual or mapped-only rings) |
| `+0x03` | `u8` | `reserved0` | `0` |
| `+0x04` | `u16` | `ring_id` | Transfer ring ID (`1..6`) |
| `+0x06` | `u16` | `ring_id_again` | Same transfer ring ID (`1..6`) |
| `+0x08` | `u64` | `ring_iova` | Ring buffer IOVA (`0` if `VIRTUAL`) |
| `+0x10` | `u8[8]` | `reserved1` | `0` |
| `+0x18` | `u16` | `n_elements` | `128` |
| `+0x1a` | `u16` | `completion_ring_id` | Target completion ring ID (`1..4`) |
| `+0x1c` | `u16` | `doorbell` | Doorbell index (`1, 2, 3, 4, 6`) |
| `+0x1e` | `u16` | `flags` | `BIT(7)` (`0x0080`) = `VIRTUAL` (no xfer ring buffer; RX payload arrives in completion footer); `BIT(8)` (`0x0100`) = `SYNC` (SCO rings) |
| `+0x20` | `u8[20]` | `reserved2` | `0` |

**`DESTROY_XFER_RING` (`msg_type = 3`) / `DESTROY_COMPLETION_RING` (`msg_type = 4`, `0x34` B):**
- `+0x00 u8 msg_type` (`3` or `4`), `+0x01 u8 0`, `+0x02 u16 ring_id`, `+0x04 u8[48] 0`.

#### F. Complete Firmware-Hardcoded Ring Topology

Firmware hardcodes ring IDs, HCI+ACL completion-ring merging, and doorbell indices. Standard HCI payload upper bounds (rounded up to 4 bytes):
- `MAX_EVENT_PAYLOAD_SIZE` = `260 + 2 = 262 -> 264` B (`footer_size = 66` words)
- `MAX_SCO_PAYLOAD_SIZE` = `255 + 3 = 258 -> 260` B (`footer_size = 65` words)
- `MAX_ACL_PAYLOAD_SIZE` = `(1024 + 4) + 4 = 1032` B (exceeds 1020 B max footer -> **must use `PAYLOAD_MAPPED`**)

**Completion Rings (create `1, 2, 3, 4` BEFORE transfer rings; ring `0` is pre-created by Context):**

| Comp Ring ID | Role | `n_entries` | `payload_size` (`footer_size`) | `intmod_delay` | Serves Transfer Ring IDs |
|---:|---|---:|---:|---:|---|
| `0` | Control ACK | `32` | `0` (`0`) | `0` | `0` (Control H2D) |
| `1` | HCI + ACL TX ACK | `256` | `0` (`0`) | `1000` | `1` (HCI H2D), `5` (ACL H2D) |
| `2` | HCI + ACL RX Event | `256` | `264` (`66`) | `1000` | `2` (HCI D2H), `6` (ACL D2H) |
| `3` | SCO TX ACK *(optional if SCO unused)* | `128` | `0` (`0`) | `0` | `3` (SCO H2D) |
| `4` | SCO RX Event *(optional if SCO unused)* | `128` | `260` (`65`) | `0` | `4` (SCO D2H) |

**Transfer Rings (create `1, 2, 3, 4, 5, 6` AFTER completion rings; ring `0` is pre-created by Context):**

| Xfer Ring ID | Role | Comp Ring | Doorbell | `n_entries` | `payload_size` (`footer`) | `mapped_payload_size` | Flags / Mode |
|---:|---|---:|---:|---:|---:|---:|---|
| `0` | Control H2D | `0` | `0` | `128` | `0x34` (`13`) | `0` | Inline footer |
| `1` | HCI CMD H2D | `1` | `1` | `128` | `264` (`66`) | `0` | Inline footer |
| `2` | HCI EVT D2H | `2` | `2` | `128` | `0` (`0`) | `0` | `VIRTUAL` (`BIT(7)`) |
| `3` | SCO TX H2D *(optional)* | `3` | `6` | `128` | `260` (`65`) | `0` | `SYNC` (`BIT(8)`), inline footer |
| `4` | SCO RX D2H *(optional)* | `4` | `6` | `128` | `0` (`0`) | `0` | `VIRTUAL \| SYNC` (`0x0180`) |
| `5` | ACL TX H2D | `1` | `3` | `128` | `0` (`0`) | `1032` | `PAYLOAD_MAPPED` |
| `6` | ACL RX D2H | `2` | `4` | `128` | `0` (`0`) | `1032` | `d2h_buffers_only` (`PAYLOAD_MAPPED`) |

*SCO rings (`3, 4`):* Context struct fields `n_completion_rings = 6` and `n_xfer_rings = 9` **must remain `6` and `9`**. Creating SCO rings `3, 4` uses ~`72 KiB` total DMA and matches tested firmware expectations verbatim; if omitting SCO for HID-only bring-up, verify firmware accepts `CREATE` of rings `1, 2, 5, 6` without `3, 4`.

#### G. Ring Operation & Doorbell Rules

1. **Pre-posting D2H RX rings (`2`, `4`, `6`) immediately after `CREATE_XFER_RING` ACKs:**
   - For `acl_d2h_ring` (`6`, `d2h_buffers_only`): pre-populate all `128` entries `i = 0..127` with `flags = PAYLOAD_MAPPED (0x01)`, `len = 1032`, `payload_iova = payloads_iova + i * 1032`, `id = (generation << 8) | i`.
   - For every D2H ring (`2`, `4`, `6`): write `ring_state.xfer_ring_head[ring_id] = 0x000f` (`15`), `dsb sy`, and ring `BAR0_DOORBELL` with `(doorbell, 0x000f)`.
2. **Enqueuing H2D packets (rings `0`, `1`, `5`):**
   - Zero `xfer_ring_head[id]`/`tail[id]` before `CREATE_XFER_RING`; increment `generation`.
   - Write entry (`flags = IN_FOOTER` for Control/HCI CMD, `MAPPED` for ACL TX) + copy payload; `dsb sy`.
   - **Wake controller:** write `BAR0 + 0x150` (`SLEEP_CONTROL`) = `2` (`AWAKE`) — without this poke, idle controllers silently ignore commands.
   - Update `ring_state.xfer_ring_head[ring_id] = new_head`, `dsb sy`, and (for non-`SYNC` rings) write `BAR0 + 0x174` (`BAR0_DOORBELL`) = `((new_head as u32) << 16) | ((doorbell as u32) << 8) | (1 << 5)`.
3. **Consuming Completion Rings (`0..4`):**
   - Poll `head = READ_ONCE(ring_state.completion_ring_head[ring_id])`. While `tail != head`:
     - Execute `dmb ishld` (`dma_rmb()`) before reading `ring[tail]`.
     - Inspect `entry.ring_id`:
       - For H2D ACKs (`0, 1, 3, 5`): validate `generation`, release `msgid` slot / complete waiter.
       - For D2H Events (`2, 4, 6`): if `d2h_buffers_only` and `(entry.flags & BIT(0))`, read `entry.len` bytes from `xfer_ring.payloads[msgid * 1032]`; otherwise read `entry.len` bytes inline from `completion_entry + 0x10`. Replenish D2H ring by incrementing `ring_state.xfer_ring_head[xfer_id] = (h + 1) % n_entries`, `dsb sy`, and ringing `BAR0_DOORBELL(xfer.doorbell, new_h)`.
     - Advance `tail = (tail + 1) % n_entries` and store `ring_state.completion_ring_tail[ring_id] = tail`.

### 2.5 Polled Mode vs MSI

- **Pure polled operation works cleanly without AIC IRQ routing:**
  - The controller writes `BAR2_BOOTSTAGE`, `BAR2_RTI_STATUS`, completion ring entries, and `ring_state.completion_ring_head[]` directly via PCIe memory writes before signaling MSI. The driver never needs to read or acknowledge any BAR0 interrupt register.
- **Mandatory Legacy INTx suppression:** Set `PCI_COMMAND.INTX_DISABLE` (`BIT(10)`) on fn 1 and keep `PORT_INTMSK` (`port_base + 0x104`) = `0xffff_ffff`. Leaving legacy INTx enabled causes a continuous level-IRQ storm because there is no software INTx ack register.
- **Recommended MSI sink for polled bring-up (4 port writes + standard PCI MSI Cap):**
  - Program `apcie` port 0's MSI doorbell so any MSI write TLP emitted by `BCM4388` terminates cleanly at the root port without hitting DART or logging `PORT_INT_MSI_ERR` / `PORT_INT_MSI_BAD_DATA`:
    1. `PORT_T602X_MSIADDR` (`port_base + 0x16c`) = `0xffff_f000`
    2. `PORT_T602X_MSIADDR_HI` (`port_base + 0x170`) = `0x0000_0000`
    3. `PORT_T602X_MSIMAP[0]` (`port_base + 0x3800`) = `0x8000_0000` (`ENABLE | target 0`)
    4. `PORT_MSICFG` (`port_base + 0x124`) = `0x0000_0001` (`EN`)
    5. Leave the corresponding AIC IRQ (`1506`) masked.
  - Enable 1-vector MSI in fn 1's PCI MSI Capability (cap ID `0x05`): write `msg_addr_lo = 0xffff_f000`, `msg_addr_hi = 0`, `msg_data = 0`, `msi_ctrl |= BIT(0)` (`MSI_ENABLE`).

### 2.6 Post-Boot HCI Framing & Vendor Initialization Sequence (`BCM4388C2`)

- **Packet framing:** Converged IPC rings carry **raw HCI packets without the 1-byte UART H4 indicator** (ring ID identifies type: ring `1` = HCI Command `[opcode_lo, opcode_hi, plen, params...]`, ring `2` = HCI Event `[evt_code, plen, params...]`, rings `5`/`6` = ACL `[handle_flags_u16, len_u16, payload...]`).
- **Required post-RTI initialization order:**
  1. *(Optional / if calibration blob supplied)* **Beamforming calibration (`0xFD97`):**
     - Payload is fixed **`0xe9` (`233`) bytes**: `+0x00 u8 0x03`, `+0x01 u16 LE blocks_left` (`blocks - 1 - i`, down to `0`), `+0x03 u8 data[0xe6]` (`230` B, zero-padded on final chunk). Wait for Command Complete (`0x0E`, opcode `0xFD97`, status `0x00`) after each chunk.
     - **M4 `J773gAP` note:** Owned live M4 ADT does **not** contain `/arm-io/bluetooth/bluetooth-taurus-calibration-bf` (macOS reads beamforming calibration from FDR via `libFDR`, and falls back if absent). If no calibration blob is available in bare-metal, skip step 1 and proceed directly to `.ptb` (`[TO-VERIFY-HW]` RF range/power without FDR cal).
  2. **Upload `.ptb` Regulatory Power Table (`0xFE0D`):**
     - Split the `3,728`-byte `.ptb` file into `ceil(len / 0xcf) = 19` chunks of **`0xcf` (`207`) bytes**.
     - Each `0xFE0D` command carries a fixed **`0xd1` (`209`)-byte parameter payload** (zero-padded on the final chunk):
       - `+0x00 u16 LE blocks_left` (`chunks - 1 - i`, counting down `18 .. 0`)
       - `+0x02 u8 data[0xcf]` (`207` raw bytes of `.ptb`)
     - Wait for Command Complete (`0x0E`, opcode `0xFE0D`, status `0x00`) after every chunk.
     - *(Do NOT use `0xFD98`; `0xFD98` is BCM4377-only.)*
  3. **`.msf` calibration file:** **Not required and not shipped for `BCM4388C2` (`Sakhalin`)** (macOS ships zero `.msf` files for `BCM4388C2`; `.msf` only existed on select `BCM4388C0` boards).
  4. **`HCI_Reset` (`0x0C03`, 0 params):**
     - Send standard `HCI_Reset` (`[0x03, 0x0c, 0x00]`) and wait for Command Complete status `0x00`.
     - `.ptb` tables uploaded via `0xFE0D` persist in patch/table RAM across `HCI_Reset`, whereas `BD_ADDR` can reset to the Broadcom placeholder.
  5. **Read & Program `BD_ADDR` (`0x1009` -> `0xFC01`):**
     - Send `HCI_Read_BD_ADDR` (`0x1009`). Broadcom's invalid default placeholder has wire bytes `[0x93, 0x76, 0x00, ??, 0x88, 0x43]` (`43:88:??:00:76:93`).
     - **Always send `Write_BD_ADDR` (`0xFC01`, 6-byte parameter) AFTER the final `HCI_Reset` (`0x0C03`)** (and re-read `0x1009` to confirm).
     - **Byte order for `0xFC01`:** Bluetooth LSB-first wire order (`LAP` at byte 0, `OUI`/`NAP` at bytes 3..5) = **byte-reversed** relative to ADT `/chosen/mac-address-bluetooth0` and `/arm-io/bluetooth/local-mac-address` (which store big-endian network order, OUI at bytes 0..2).
  6. **Additional vendor commands / HCI quirks on `BCM4388C2`:**
     - No baud-rate, sleep, or coex vendor commands are required over PCIe to establish BR/EDR or BLE HID connections.
     - **Controller HCI quirks:**
       - `BROKEN_MWS_TRANSPORT_CONFIG`: do not issue `Get MWS Transport Layer Configuration` (`0x140C`).
       - `BROKEN_LE_CODED`: do not request LE Coded PHY in LE scan/create-connection commands.
       - `FIXUP_LE_EXT_ADV_REPORT_PHY`: firmware sets reserved bits in `Primary_PHY`/`Secondary_PHY` of LE Extended Advertising Report events (`0x3E` subevent `0x0D`); mask/normalize to valid 1M/2M values.

### 2.7 Stepping (`C2`) & Module Vendor (`AMKOR` vs `USI`) Detection on M4 Mac Mini (`Sakhalin`)

1. **Authoritative hardware source — BAR0 OTP (`BAR0 + 0x415c`, `0xe0` bytes):**
   - Readable immediately after the §2.1 PCI config window writes and **before** loading firmware.
   - Read `224` (`0xe0`) single bytes from `BAR0 + 0x415c .. BAR0 + 0x423b`.
   - Parse sequential TLV records at offset `i = 0` while `i + 1 < 0xe0`:
     - `type = otp[i]`, `length = otp[i + 1]`. Stop if `type == 0` or `i + 2 + length > 0xe0`.
     - Match **`type == 0x15` (`SYS_VENDOR`)** (`type == 0x80` is `CIS`, skip):
       - Require `length >= 6` and `le32(payload[0..4]) == 0x0000_0008`.
       - `payload[4..]` holds **two consecutive NUL-terminated ASCII strings** containing space-separated `<tag>=<value>` tokens:
         1. **`chip_params`:** extract `s=<stepping>` (e.g. `s=C2` -> lowercased `"c2"` -> `BCM4388C2`).
         2. **`board_params`:** extract `M=<module>` (e.g. `M=WLMT` = Willamette), **`V=<vendor>`**, and `m=<version>` (e.g. `m=4.9`).
       - **Vendor code translation:** **`V=a` -> `AMKOR`**, **`V=u` -> `USI`**.
     - Advance `i += 2 + length`.
2. **ADT board metadata (`J773gAP`):**
   - `/arm-io/wlan/module-instance` = `"sakhalin"`
   - `/arm-io/wlan/wifi-antenna-sku-info` = `[0x1, 0x0, 0x3358, 0x0]` (ASCII `"X3"`)
   - `/product/wifi-chipset` = `"4388"`
   - `/chosen/mac-address-bluetooth0` and `/arm-io/bluetooth/local-mac-address` = 6-byte big-endian Bluetooth MAC (reverse before `0xFC01`)
   - ADT does **not** identify `AMKOR` vs `USI`; read BAR0 OTP `+0x415c` `V=` directly.
3. **`AMKOR` vs `USI` firmware differences for `BCM4388C2` `Sakhalin`:**
   - **`.bin` differs between `AMKOR` and `USI`:** `BCM4388C2_*_Willamette_Sakhalin_CLPC_3ANT_OS_AMKOR_*.bin` (`621,805` B) and `*_USI_*.bin` (`621,771` B) differ in length and payload (`45,515` byte differences). Select the `.bin` matching OTP `V=a` (`AMKOR`) vs `V=u` (`USI`).
   - **`.ptb` is identical between `AMKOR` and `USI`:** both `Sakhalin` `BCM4388C2` `.ptb` files (`3,728` B) are byte-for-byte identical (`0` byte differences).
