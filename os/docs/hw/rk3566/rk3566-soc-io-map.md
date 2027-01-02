---
doc_id: rk3566.rk3566-soc-io-map
platform: rk3566
last_verified: 2027-01-01
revision: 20
confidence: COMMUNITY-RE
upstream_baseline: "Rockchip RK3568 TRM V1.1 (2021-03-01), Radxa ZERO 3W schematic V1.11 (2023-09-21), MakepadOS RK3399 drivers"
applies_to: "Radxa ZERO 3W, RK3566, 1 GB LPDDR4"
---

# RK3566 host registers and Radxa ZERO 3W wiring

This is a Stage A specification, written before a board was available. [COMMUNITY-RE] Unless a claim carries its own tag, SoC facts come from the published RK3568 Technical Reference Manual, which covers the RK3566 (the same register map, chip ID 0x3566), and board facts from the published Radxa schematic V1.11. Only claims marked [VERIFIED-HW] were seen on hardware: by MakepadOS in its second to eighth and fifteenth trial boots, or by the stock system where the text says so, on the RK3566 of the [MicroDuck](microduck-face-board-v1.md).

**VERIFY ON HARDWARE** marks a detail that a driver must read back or probe before it depends on it. A driver must not replace such a mark with a guess. Read the live device tree first: its nodes, reservations and interrupts win over this file.

Addresses are physical. "CRU+0x33C" means an offset from that block's base. Bit ranges are inclusive.

## What differs from the RK3399

| Item | RK3399 (our board) | RK3566 | Consequence |
|---|---|---|---|
| CPU | 2x A72 + 4x A53, ARMv8.0-A | 4x Cortex-A55, ARMv8.2-A, one cluster, shared L3 | No big/little placement. LSE atomics are present. Read the ID registers before use |
| L1 | 32-48 KiB | 32 KiB I + 32 KiB D per core | Read line sizes from CTR_EL0 |
| DRAM | 4 GB class | 1 GB at 0x0000_0000 through 0x3fff_ffff | All DRAM is below 4 GiB, so every buffer suits a 32-bit DMA master |
| I/O aperture | 0xf800_0000 up | 0xfc00_0000 up; 0xf000_0000 up if PCIe windows are mapped | The RK3399 aperture start is wrong here |
| Interrupt controller | GIC-500 | GIC-600, GICv3 | Same GICv3 driver, other bases and redistributor stride checks |
| GPIO writes | Read-modify-write | High half is a write mask | See [GPIO](#gpio-and-pin-routing). The RK3399 GPIO driver cannot be reused as is |
| Pin routing | Mux field only | Mux field and a group select | Receive pins stay dead if the group select is wrong |
| USB3 power domain | PD_USB3 | PD_PIPE | Other PMU bits |
| Translation granule | 4 KiB | 4 KiB | No change |

Affinity: on the Cortex-A55 the core number is in MPIDR_EL1 Aff1, not Aff0. [PROVISIONAL] Expect 0x000, 0x100, 0x200 and 0x300. Take the CPU `reg` values from the live device tree for PSCI `CPU_ON`, and match redistributors on the whole affinity. **VERIFY ON HARDWARE**.

## Memory map

| Range | Use |
|---|---|
| 0x0000_0000 - 0x3fff_ffff | DRAM on the 1 GB board |
| 0x4000_0000 - 0xefff_ffff | No DRAM on this board. Leave unmapped so that a stray pointer faults |
| 0xf000_0000 - 0xfbff_ffff | PCIe windows. Unused on this board |
| 0xfc00_0000 - 0xfe8d_ffff | Peripherals. Map Device-nGnRnE |
| 0xffff_0000 up | BootROM |

**VERIFY ON HARDWARE**: the secure firmware (BL31, optional trusted OS) and any crash-log area reserve low DRAM. Subtract `/memreserve/` and `/reserved-memory` from the live tree. Do not copy the RK3399 reservation table.

The BootROM tries SPI NOR, SPI NAND, NAND, eMMC and then the SDMMC0 card, and falls back to USB download mode on the OTG port.

## Interrupt controller

The manual's interrupt table lists INTIDs. A device tree SPI number is INTID minus 32. This file gives both. All SPIs listed are level-high.

| Item | Value |
|---|---|
| GICD | 0xfd400000, 64 KiB |
| ITS | [PROVISIONAL] 0xfd440000, translation page at 0xfd450000 |
| GICR | [PROVISIONAL] 0xfd460000, stride 0x20000 (RD frame, then SGI frame at +0x10000), four frames, 0x80000 in total |
| SGI / PPI / SPI | INTID 0-15 / 16-31 / 32-351 (320 SPIs) |
| Priority | 32 levels: the top five bits of the priority byte |
| GIC error, fault, PMU | INTID 52, 53, 54 |

The ITS and GICR addresses follow from the GIC-600 page order (distributor, two message pages, trace and performance pages, two ITS pages, redistributors). The reset values of SYS_GRF+0x3c0 and +0x3c4, 0xfd40 and 0xfd45, agree with the distributor and translation pages. **VERIFY ON HARDWARE**: compare with the live tree, then read GICR_TYPER of each frame and check that the affinities are the four cores and that `Last` is set on the fourth.

Wake each redistributor before enabling its PPIs. Do not enable LPIs or the ITS during first bring-up. [UNKNOWN] The memory attributes that this SoC's ITS tables need are not established.

### Idle waits and entry level

Measured on the MicroDuck's RK3566, four Cortex-A55, MIDR 0x412fd050.

| Item | Value | Evidence |
|---|---|---|
| Exception level the loader enters the kernel at | EL2 | [VERIFIED-HW] MakepadOS, sixth trial boot, `entry_el=2` |
| `wfe` right after a spinlock was taken and released | Returns after 0 us | [VERIFIED-HW] Same boot. One sample |
| The next `wfe`, with nothing in between | Returns after 3372 us, within the 4 ms tick | [VERIFIED-HW] Same boot. One sample |
| Empty returns from `wfe` in an idle loop that takes a spinlock on each pass | About 17 million per core in 24.5 s, on all four: 69,330,966 in total | [VERIFIED-HW] Same boot |
| Empty returns from a masked `wfi` in the same loop | 5906 on the boot core and 0 on the other three, in 24.554 s | [VERIFIED-HW] MakepadOS, seventh trial boot |

- So the lock leaves the core's event register set, and an idle loop of lock, unlock and `wfe` never sleeps. [PROVISIONAL] The cause is the exclusive load and store of the lock: the architecture sets the event when the global monitor for the core leaves the exclusive state.
- [DATASHEET] `wfi` does not look at the event register. A pending interrupt ends it even while PSTATE.I masks it. With interrupts masked from the last look for work until after the `wfi`, an interrupt in between stays pending and is not lost.
- [DATASHEET] `sev` does not end a `wfi`. Every wake of a core that waits this way has to be an interrupt.
- [VERIFIED-HW] **The masked `wfi` sleeps.** All four cores together returned empty 11,739 times less often than with `wfe`, in 10 ms less time. The boot core's 5906 are close to the 6138 ticks of 4 ms in that time; its other timer interrupts had work. The watchdog was fed throughout and the trial ended at its deadline.

The generic timer PPIs are architectural: INTID 30 for the non-secure physical timer, 27 for the virtual timer. The system counter runs from the 24 MHz crystal. **VERIFY ON HARDWARE** with CNTFRQ_EL0.

## Register windows

| Block | Base |
|---|---|
| PMU / PMU_GRF / PMU_CRU | 0xfdd90000 / 0xfdc20000 / 0xfdd00000 |
| CRU / SYS_GRF | 0xfdd20000 / 0xfdc60000 |
| CPU_GRF / DDR_GRF / PIPE_GRF | 0xfdc30000 / 0xfdc40000 / 0xfdc50000 |
| PIPE_PHY_GRF 0 / 1 / 2 | 0xfdc70000 / 0xfdc80000 / 0xfdc90000 |
| USBPHY_U3_GRF / USBPHY_U2_GRF / USB_GRF | 0xfdca0000 / 0xfdca8000 / 0xfdcf0000 |
| System SRAM | 0xfdcc0000, 64 KiB |
| Mailbox / spinlock | 0xfe780000 / 0xfde30000 |

The secure CRUs at 0xfdd10000 and 0xfdd30000 belong to firmware. Leave them alone.

| Block | Base | INTID | SPI |
|---|---|---|---|
| UART0 | 0xfdd50000 | 148 | 116 |
| UART1 | 0xfe650000 | 149 | 117 |
| UART2 | 0xfe660000 | 150 | 118 |
| UART3 | 0xfe670000 | 151 | 119 |
| UART4 | 0xfe680000 | 152 | 120 |
| UART5 | 0xfe690000 | 153 | 121 |
| UART6 / 7 / 8 | 0xfe6a0000 / 0xfe6b0000 / 0xfe6c0000 | 154 / 155 / 156 | 122 / 123 / 124 |
| UART9 | 0xfe6d0000 | 157 | 125 |
| I2C0 | 0xfdd40000 | 78 | 46 |
| I2C1 | 0xfe5a0000 | 79 | 47 |
| I2C2 | 0xfe5b0000 | 80 | 48 |
| I2C3 | 0xfe5c0000 | 81 | 49 |
| I2C4 | 0xfe5d0000 | 82 | 50 |
| I2C5 | 0xfe5e0000 | 83 | 51 |
| SDMMC0 (microSD) | 0xfe2b0000 | 130 | 98 |
| SDMMC1 (Wi-Fi SDIO) | 0xfe2c0000 | 131 | 99 |
| SDMMC2 | 0xfe000000 | 132 | 100 |
| eMMC | 0xfe310000 | 51 | 19 |
| USB3_0, OTG | 0xfcc00000, 4 MiB | 201 | 169 |
| USB3_1, host | 0xfd000000, 4 MiB | 202 | 170 |
| USB2 host 0 | EHCI 0xfd800000, OHCI 0xfd840000 | EHCI 162, OHCI 163 | 130, 131 |
| USB2 host 1 | EHCI 0xfd880000, OHCI 0xfd8c0000 | EHCI 165, OHCI 166 | 133, 134 |
| USB2 PHY for USB3 ports / for host ports | 0xfe8a0000 / 0xfe8b0000 | 167 / 168 | 135 / 136 |
| PIPE PHY 0 / 1 / 2 | 0xfe820000 / 0xfe830000 / 0xfe840000 | | |
| GPIO0 | 0xfdd60000 | 65 | 33 |
| GPIO1 / 2 / 3 / 4 | 0xfe740000 / 0xfe750000 / 0xfe760000 / 0xfe770000 | 66 / 67 / 68 / 69 | 34 / 35 / 36 / 37 |
| SPI0-3 | 0xfe610000, 0xfe620000, 0xfe630000, 0xfe640000 | 135-138 | 103-106 |
| PWM0-3 blocks | 0xfdd70000, 0xfe6e0000, 0xfe6f0000, 0xfe700000 | 114-117 | 82-85 |
| Watchdog, non-secure | 0xfe600000 | 181 | 149 |
| Timers, non-secure | 0xfe5f0000 | 141-146 | 109-114 |
| TSADC / SARADC | 0xfe710000 / 0xfe720000 | 147 / 125 | 115 / 93 |
| DMAC0 / DMAC1, non-secure | 0xfe530000 / 0xfe550000 | 46 / 48 | 14 / 16 |
| TRNG, non-secure | 0xfe388000 | | |
| Core PMU, cores 0-3 | | 260-263 | 228-231 |

DMAC0 request lines, transmit then receive: UART0 0/1, UART1 2/3, UART2 4/5, UART3 6/7, UART4 8/9, UART5 10/11, UART9 18/19.

## Clocks, resets and power

CRU, PMU_CRU, all GRF blocks and the PMU's soft controls use a **write mask**: bits [31:16] select which of bits [15:0] a write changes. A write with a zero high half does nothing. Gate bit 1 stops a clock. Reset bit 1 holds the block in reset.

| Array | CRU | PMU_CRU |
|---|---|---|
| Clock select | 0x100 + 4n | 0x100 + 4n |
| Clock gate | 0x300 + 4n | 0x180 + 4n |
| Soft reset | 0x400 + 4n | 0x200 + 4n |

CRU+0xd4 and +0xd8 are the first and second global resets.

Gates (register offset, then bits):

| Block | Gate |
|---|---|
| USB3_0 | CRU+0x328: aclk 8, ref 9, suspend 10, pipe 11 |
| USB3_1 | CRU+0x328: aclk 12, ref 13, suspend 14, pipe 15 |
| PIPE bus and GRF | CRU+0x328: aclk_pipe 0, pclk_pipe 1, bus interface 2 and 3, pclk_pipe_grf 7 |
| SDMMC0 / SDMMC1 | CRU+0x33c: hclk 0, clk 1 / hclk 2, clk 3 |
| eMMC | CRU+0x324: aclk 5, hclk 6, bclk 7, cclk 8, tclk 9. Its bus, CRU+0x320: aclk 7, hclk 8, interconnect 9 and 10 |
| USB2 hosts | CRU+0x340: bus 0-5, usb_grf 6, host 0 12 and 13, host 1 14 and 15 |
| UART1 | CRU+0x36c: pclk 12, clk 13, frac 14, sclk 15 |
| UART2 / 3 / 4 / 5 | CRU+0x370: pclk, clk, frac, sclk at 0-3 / 4-7 / 8-11 / 12-15 |
| UART7 / 9 | CRU+0x374: the same order at 4-7 / 12-15 |
| I2C1 / 2 / 3 / 4 / 5 | CRU+0x378: pclk 0, clk 1 / 2, 3 / 4, 5 / 6, 7 / 8, 9 |
| I2C parent for I2C1-5 | CRU+0x380: 10 |
| GPIO1 / 2 / 3 / 4 | CRU+0x37c: pclk 2, dbclk 3 / 4, 5 / 6, 7 / 8, 9 |
| USB2 PHY GRF, PIPE PHY pclk | CRU+0x388: 7 and 8, 4-6 |
| Watchdog | CRU+0x368: pclk 13, tclk 14 |
| TSADC | CRU+0x368: pclk 4, clk_tsen 5, clk 6 |
| PWM8-11 | CRU+0x37c: pclk 13, clk 14, capture 15 |
| I2C0 / GPIO0 | PMU_CRU+0x184: pclk 0, clk 1 / 9, 10 |
| USB2 PHY 24 MHz references | PMU_CRU+0x188: 1, 2 |

Resets:

| Block | Reset |
|---|---|
| USB3_0 / USB3_1 | CRU+0x424: 4 / 5 |
| PIPE bus / PIPE GRF | CRU+0x420: 0 and 2 / 5 |
| SDMMC0 / SDMMC1 | CRU+0x434: hreset 3, reset 4 / 5, 6 |
| eMMC | CRU+0x41c: aclk 5, hclk 6, bclk 7, cclk 8, tclk 9. Its bus, CRU+0x418: aclk 0, hclk 1 |
| USB2 bus, hosts | CRU+0x438: bus 0-2, usb_grf 3, host 0 4-6, host 1 7-9 |
| I2C1 / 2 / 3 / 4 / 5 | CRU+0x458: 2, 3 / 4, 5 / 6, 7 / 8, 9 / 10, 11 |
| UART1 | CRU+0x460: 10, 11 |
| UART2 / 3 / 4 / 5 / 7 / 9 | CRU+0x464: 0, 1 / 2, 3 / 4, 5 / 6, 7 / 10, 11 / 14, 15 |
| USB2 PHY for USB3 ports | CRU+0x474: power-on 0, OTG port 1, host port 2 |
| USB2 PHY for host ports | CRU+0x474: power-on 3, ports 4 and 5 |
| PIPE PHY 0 / 1 / 2 | CRU+0x470: 4, 5 / 6, 7 / 8, 9 |
| I2C0 / GPIO0 | PMU_CRU+0x200: 3, 4 / 9, 10 |
| TSADC / its PHY | CRU+0x460: 1, 2 / CRU+0x474: 7 |
| PWM8-11 | CRU+0x45c: 2, 3 |

In each two-bit pair one bit is the bus reset and one the function reset. Assert and release both together.

Clock selects a driver needs:

| Clock | Field |
|---|---|
| UARTn | CRU+0x1d0 (UART1), 0x1d8 (2), 0x1e0 (3), 0x1e8 (4), 0x1f0 (5), 0x200 (7), 0x210 (9). [13:12] output: 0 divided source, 1 fractional, 2 24 MHz (reset). [9:8] source: 0 GPLL, 1 CPLL, 2 USB PHY 480 MHz. [6:0] divider minus 1 |
| UARTn fraction | The next register: numerator [31:16], denominator [15:0]. This one has no write mask |
| I2C1-5 | CRU+0x21c [9:8]: 0 200 MHz, 1 100 MHz, 2 24 MHz (reset), 3 100 MHz from CPLL |
| I2C0 | PMU_CRU+0x10c [6:0]: divider minus 1 |
| SDMMC0 / SDMMC1 | CRU+0x178 [10:8] / [14:12]: 0 24 MHz (reset), 1 400 MHz, 2 300 MHz, 3 100 MHz, 4 50 MHz, 5 750 kHz |
| PWM8-11 | CRU+0x220 [11:10]: 0 100 MHz, 1 24 MHz (reset), 2 100 MHz from CPLL |
| TSADC | CRU+0x1cc: divider [14:8], tsen source [5:4], tsen divider [2:0] |
| USB2 bus | CRU+0x180: aclk [1:0], hclk [3:2], pclk divider [7:4] |

The named rates hold only while the PLLs run at the rates the loader set. Read the PLL settings back before computing a divisor. **VERIFY ON HARDWARE**.

### Power domains

USB3 and the PIPE PHYs are in PD_PIPE. The domains are on at reset, but a loader may have turned one off.

| Register | Offset from PMU | PD_PIPE |
|---|---|---|
| Software bus idle request | 0x50 | bit 11, 1 requests idle (USB2 host bus: 14) |
| Bus idle acknowledge / state | 0x60 / 0x68 | bit 11 (USB2 host bus: 14) |
| Power state | 0x98 | bit 8: 0 on, 1 off |
| Software power gate | 0xa0 | bit 8: 0 on, 1 off |

The software gate's other bits: GPU 0, NPU 1, VPU 2, RKVENC 3, RKVDEC 4, RGA 5, VI 6, VO 7, CENTER 9. Never gate CENTER.

**NPU and RGA are easy to confuse.** [DT-VERIFIED] The NPU is at 0xfde40000, in PD_NPU. 0xfdeb0000 is the RGA, the 2D engine. PD_NPU says nothing about whether the RGA may be read.

The idle, clock and reset bits of PD_RGA are in [the VEPU121 card](rk3566-vepu121.md). That encoder is documented for JPEG only. H.264 belongs to the VEPU540, and the bits of its PD_RKVENC are in [its card](rk3566-vepu540.md).

The eighth trial boot logged how the loader left the NPU. It read **only** the PMU (0xfdd90000: +0x50, 0x60, 0x68, 0x98 and 0xa0) and the CRU (0xfdd20000: +0x11c, 0x120, 0x30c, 0x310 and 0x408), and wrote nothing. It intentionally did **not** read the NPU's version registers at 0xfde40000. [PROVISIONAL] The NPU's bus idle bit, the place of some of its clock gates and the power and lock of its parent PLL are [not settled](../../../../docs/hw-specs/rk3566-rknpu2.md), and a read without a clock can hang the bus. Gate 0 has to confirm them first.

| Registers | Value as the loader left them | Seen by |
|---|---|---|
| PMU+0x98 power state, +0xa0 power gate | 0x3, 0x3: GPU and NPU off, every other domain on | [VERIFIED-HW] MakepadOS, eighth trial boot |
| PMU+0x50 idle request, +0x60 acknowledge, +0x68 state | 0x0, 0x6, 0x6 | [VERIFIED-HW] Same boot |
| CRU+0x11c, +0x120 NPU clock selects | 0x11, 0x53 | [VERIFIED-HW] Same boot |
| CRU+0x30c, +0x310 clock gates | 0x0, 0x0: none closed | [VERIFIED-HW] Same boot |
| CRU+0x408 resets | 0x0: none asserted | [VERIFIED-HW] Same boot |

[PROVISIONAL] The two idle bits that are set, 1 and 2, are then the GPU's and the NPU's, in the order of their power bits. With both domains off, this reading does not show which is which.

Power up: clear the gate bit, wait for the state bit to read 0, release the bus idle request, wait for acknowledge and state to read 0. Power down is the reverse order. Bound each wait and fail closed: an access to a domain that is off can hang the bus. First bring-up should only check that PD_PIPE is on, and refuse to touch USB3 if it is not.

## UART

The UARTs are DesignWare 8250 with 32-bit registers at a 4-byte stride and 64-byte FIFOs.

| Offset | Register |
|---|---|
| 0x00 | Receive / transmit / divisor low |
| 0x04 | Interrupt enable / divisor high |
| 0x08 | FIFO control / interrupt identity |
| 0x0c, 0x10, 0x14, 0x18 | Line control, modem control, line status, modem status |
| 0x7c | UART status: busy 0, TX not full 1, TX empty 2, RX not empty 3 |
| 0x80 / 0x84 | TX / RX FIFO level |
| 0x88 | Software reset of the UART and FIFOs |
| 0xa4 / 0xa8 | Halt TX / DMA acknowledge |
| 0xf4 / 0xf8 / 0xfc | Parameters 0x00043ff2 / version 0x3330382a / type 0x44570110 |

Our RK3399 UART driver uses the same registers. Its bases and its fixed 24 MHz input do not carry over. A write to line control while the UART is busy raises the busy-detect interrupt (identity 7), cleared by reading UART status.

Baud = input clock / (16 x divisor):

| Rate | Input clock and divisor | How |
|---|---|---|
| 1.5 M (console) | 24 MHz, 1 | Reset clock. Nothing to change |
| 1 M | 16 MHz, 1 | 480 MHz / 30 |
| 2 M | 32 MHz, 1 | 480 MHz / 15 |
| 3 M | 48 MHz, 1 | 480 MHz / 10 |
| 1 M, without the USB PHY's PLL | 16.054 MHz, 1 | [VERIFIED-HW] GPLL 1188 MHz / 74, 0.34% fast. No fraction |
| 1 M, the same with a divisor of 2 | 32.108 MHz, 2 | [VERIFIED-HW] GPLL 1188 MHz / 37, 0.34% fast. No fraction |
| 1 M, exact | 16 MHz, 1 | [VERIFIED-HW] GPLL 1188 MHz / 3, then the fractional divider: 396 MHz x 4 / 99. Its gate is bit 2 of the UART's four |
| 4 M | 64 MHz, 1 | [PROVISIONAL] Fractional divider. No integer divider of 480 MHz or 1200 MHz gives it |

**A byte from the FIFO takes longer than its 10 bits.** UART3 sent 48 bytes to itself in the twentieth trial boot, and the time from the first byte's arrival to the last one's was taken. A period of 11 bits and 3 input clocks a byte, or 11 + 3 / (16 x divisor) bits, fits all five within 3 us. The last two are from the twenty-first boot, which also measured 518 us again on the GPLL / 37:

| Input clock and divisor | 47 bytes, measured | At 11 bits + 3 clocks | At 10 bits |
|---|---|---|---|
| GPLL / 74, 1 | [VERIFIED-HW] 524 us | 524.0 us | 468.4 us |
| GPLL / 37, 2 | [VERIFIED-HW] 518 us | 519.6 us | 468.4 us |
| GPLL / 3 x 4 / 99, 1 | [VERIFIED-HW] 526 us | 525.8 us | 470.0 us |
| Crystal, 1 (1.5 Mbaud) | [VERIFIED-HW] 353 us | 350.5 us | 313.3 us |
| Crystal, 2 (750 kbaud) | [VERIFIED-HW] 693 us | 695.2 us | 626.7 us |

- [VERIFIED-HW] The GPLL runs at 1188 MHz. Its registers read 0x2063 at CRU+0x40 and 0x1441 at CRU+0x44, which is 24 MHz x 99 / 2. The [microphones' clock](rk3566-audio.md) comes from the same PLL, and their frames came within 0.2% of the count for 1188 MHz. So the extra time is in the bytes, not in the clock.
- [PROVISIONAL] The period's formula, as the manual does not give it. It was fitted to the first three spans and predicted the crystal's two within 3 us.
- [VERIFIED-HW] Against the crystal at the same divisor, 693 us x 3/4 = 519.8 us, the 518 us of the GPLL / 37 are 0.3% short, as 1188 MHz / 37 predicts. All fifteen servos of the MicroDuck then answered at that rate. **Use it for the MicroDuck's servo bus.**
- To prove a rate, compare its span with the crystal's **at the same divisor**. A byte then has the same number of input clocks on both, so the spans compare as the rates do, whatever the formula is.
- The fractional divider also works on the undivided GPLL: 1188 MHz x 4 / 297 took 525 us in the nineteenth trial boot, which fits 16 MHz. Revision 16 took that for 14.32 MHz.
- [VERIFIED-HW] On 480 MHz / 30 only 8 of the 48 bytes came back within 2 ms in all three boots. [UNKNOWN] What the USB PHY's PLL needs to run.

The servo rates of 1 to 4 Mbaud therefore need a clock change; the 24 MHz reset clock reaches none of them. The 480 MHz source exists only while the USB PHY's PLL runs; the GPLL / 37 needs no PHY. The console stays at **1.5 Mbaud 8N1**, and the kernel should keep the divisor the loader set.

### Half duplex for a servo bus

The UART has no direction control for a single-wire bus. There are two workable arrangements:

1. **USB adapter** (the default): a USB serial converter on the host port turns the bus around in its own hardware.
2. **Direct**: UART4 or UART5 on the header with an external tri-state buffer. A GPIO drives the buffer's direction.

For the direct option, drop the direction only when line status bit 6 (transmitter empty) is set. Bit 5 says only that the FIFO is empty; the last byte is still in the shift register. At 1 Mbaud a byte lasts 10 us, and the servo can reply after its return delay, so do the turnaround on the realtime core or from the transmit interrupt. A driver that leaves its receiver on reads its own bytes back and must discard exactly that many. Tying TX and RX together without a buffer is not supported: the push-pull TX would fight the servo.

## I2C

| Offset | Register | Fields |
|---|---|---|
| 0x00 | CON | enable 0; mode [2:1]; start 3; stop 4; NAK the last byte 5; stop on NAK 6; data hold [10:8]; start setup [13:12]; stop setup [15:14]; version [31:16], 3 in the manual, 4 on the silicon's I2C3: [see below](#i2c-version) |
| 0x04 | CLKDIV | low [15:0], high [31:16] |
| 0x08 | MRXADDR | address byte with the R/W bit in bit 0; valid flags 24, 25, 26 for the three bytes |
| 0x0c | MRXRADDR | register address, same valid flags |
| 0x10 / 0x14 | MTXCNT / MRXCNT | byte counts, 0 to 32. Writing them starts the transfer |
| 0x18 / 0x1c | IEN / IPD | byte sent 0, byte received 1, MTXCNT done 2, MRXCNT done 3, start 4, stop 5, NAK 6, slave held SCL 7. Write 1 to clear IPD |
| 0x20 | FCNT | bytes finished |
| 0x24 | SCL_OE_DB | SCL debounce |
| 0x100 - 0x11c | TXDATA0-7 | 32 bytes, little-endian. The first byte is the address |
| 0x200 - 0x21c | RXDATA0-7 | 32 bytes, little-endian |
| 0x220 / 0x224 | ST / DBGCTRL | line state / filter and stretch controls |

Modes: 0 transmit; 1 send address and register, repeated start, receive; 2 receive; 3 as 1 with the read bit in the first address.

SCL high = (high + 1) x 8 input clocks; SCL low = (low + 1) x 8. For up to 400 kHz:

| Input | high + low + 2 | SCL |
|---|---|---|
| 24 MHz | 8 | 375 kHz |
| 100 MHz | 32 | 390.6 kHz |
| 200 MHz | 63 | 396.8 kHz |

Fast mode needs 1.3 us low and 0.6 us high, so make low the larger part. At 24 MHz a step is 333 ns: register fields `low = 4` (5 steps, 1.67 us) and `high = 2` (3 steps, 1.0 us) give 375 kHz.

A receive longer than 32 bytes continues by writing MRXCNT again. Set NAK-last only for the final block. The register layout is the one our RK3399 I2C driver uses; only the bases, clock setup and interrupts change.

### I2C version

The manual gives the reset value of CON as 0x00030000. [VERIFIED-HW] On RK3566 silicon I2C3 reads 0x00040300 once it runs: version 4, with a data hold of 3. A driver of I2C3 accepts exactly the versions 3 and 4 and prints the raw register. Before it writes to a chip, it reads that chip's identity, which a controller with other registers would not return. The other ports need version 3 until their value has been read. [VERIFIED-HW] Version 4 takes the registers above as far as an LED driver on I2C3 needs them: CON, CLKDIV, the byte counts, IPD and the data registers. [PROVISIONAL] The rest is the same too.

The two sensors need different modes, see [the peripheral specification](microduck-peripherals.md): the LSM6DSV16X takes a register address and a repeated start (mode 1), the BNO085 takes plain writes and plain reads (modes 0 and 2) and stretches the clock.

## SD, SDIO and eMMC

SDMMC0-2 are the DesignWare Mobile Storage Host with an internal DMA controller, the same family as the RK3399's. Our driver's command, FIFO and DMA logic is the starting point.

Differences to handle:

- Bases, interrupts, gates and resets above. The clock source is one of six fixed rates, and [PROVISIONAL] the card clock is half of it before the controller's own divider. **VERIFY ON HARDWARE** by timing a block read.
- Sample and drive phases are in the CRU: SDMMC0 +0x580 and +0x584, SDMMC1 +0x588 and +0x58c, SDMMC2 +0x590 and +0x594. The RK3399 values do not carry over. Start at 25 MHz default speed, where the reset phases should do.
- microSD card detect is GPIO0_A4, active low, on the 3.3 V PMUIO1 domain.
- The eMMC controller at 0xfe310000 is a different, SDHCI-type block. The eMMC is optional on this board. It is not needed for bring-up.

Identify at 400 kHz or below. If the fixed halving is confirmed, the 750 kHz source gives 375 kHz.

### The MicroDuck's Wi-Fi card on SDMMC1

| Item | Value | Seen by |
|---|---|---|
| Ready R4 | 0xf1ff8000: ready, 7 I/O functions, no memory, `S18A` = 1, window 0xff8000 | [VERIFIED-HW] MakepadOS, fourth trial boot, after an I/O reset and CMD0 |
| Bus once Wi-Fi runs | 4 bits, SDR104, 1.80 V, driver type B, 150 MHz requested and 148.5 MHz actual | [VERIFIED-HW] Stock system |
| Function 1, vendor:device and class | 0297:5348, 0x00 | [VERIFIED-HW] Stock system, and MakepadOS, fifth trial boot |
| Function 2 | 0298:5349, 0x07 | [VERIFIED-HW] Stock system, and MakepadOS, fifth trial boot |
| Function 3 | 0299:534a, 0x02 | [VERIFIED-HW] Stock system, and MakepadOS, fifth trial boot |
| Function 4 | 029a:534b, 0x03 | [VERIFIED-HW] Stock system, and MakepadOS, fifth trial boot |
| Function 5 | 029b:534c, 0x04 | [VERIFIED-HW] Stock system, and MakepadOS, fifth trial boot |
| Function 6 | 029c:534d, 0x04 | [VERIFIED-HW] Stock system, and MakepadOS, fifth trial boot |
| Function 7 | 029d:534e, 0x06 | [VERIFIED-HW] Stock system, and MakepadOS, fifth trial boot |
| Largest block of functions 1 to 7 | 512 bytes each | [VERIFIED-HW] MakepadOS, fifth trial boot |
| Common ID, vendor:device | 0296:5347 | [VERIFIED-HW] MakepadOS, fifth trial boot |
| Relative card address | 0x0001 | [VERIFIED-HW] Stock system, and MakepadOS, fifth trial boot |
| CCCR 0x00 / 0x01, 0x08, 0x13 | 0x43 / 0x03, 0x87, 0x01 | [VERIFIED-HW] MakepadOS, fifth trial boot |
| CCCR 0x07 once set to 4 bits | 0xc6 | [VERIFIED-HW] MakepadOS, fifth trial boot |
| Clock phase registers, CRU +0x588 and +0x58c | 4 and 0 | [VERIFIED-HW] MakepadOS, fifth trial boot, before any tuning |

[VERIFIED-HW] The card completes CMD11 on this board. In its fifth trial boot MakepadOS got `S18A` = 1, sent CMD11 and enumerated all seven functions behind it, at 400 kHz or less. The host stops the card clock if a card does not follow. The pads stay at [the level the loader selected](#io-voltage-selection) throughout.

## USB

### Ports

| Connector | Controller | Speed | VBUS |
|---|---|---|---|
| USB-C 1, OTG and power input | USB3_0 at 0xfcc00000 | USB 2.0 only: the RK3566 has no SuperSpeed lanes for it | Board supply input. Never drive VBUS here |
| USB-C 2, host | USB3_1 at 0xfd000000 | USB 2.0 and SuperSpeed | From a load switch that the V1.11 schematic keeps always on |
| None by default | USB2 host 0 and 1 | USB 2.0 | One pair reaches header pins 27/28 only after moving two resistors |

USB-C 1 is also the BootROM download port and the natural place for a CDC ACM gadget console. Its connector is the 5 V input, so a host that powers the board must supply enough current.

USB-C 2's SuperSpeed pair passes an orientation switch. GPIO0_C5 (net `USB3.0_EN_H`) drives its select line; which level is which orientation is **VERIFY ON HARDWARE**. The USB 2.0 pair needs no orientation, so USB 2.0 works both ways round without any Type-C logic.

### Controllers

Both are Synopsys DWC3 with xHCI. GSNPSID at +0xc120 reads 0x5533300a (release 3.00a). The global registers sit at the offsets our RK3399 driver uses: GSBUSCFG0 0xc100, GCTL 0xc110, GUCTL1 0xc11c, GUCTL 0xc12c, GUSB2PHYCFG0 0xc200, GUSB3PIPECTL0 0xc2c0, GTXFIFOSIZn 0xc300 + 4n, GRXFIFOSIZ0 0xc380.

Delta against our RK3399 driver:

| Step | RK3399 | RK3566 |
|---|---|---|
| Bases | 0xfe800000, 0xfe900000 | 0xfcc00000, 0xfd000000 |
| Host interrupt | SPI 110 | SPI 170 (OTG: SPI 169) |
| Power domain | PD_USB3 | PD_PIPE |
| Clocks and resets | RK3399 CRU | Tables above |
| USB 2.0 PHY control | RK3399 GRF | USBPHY_U3_GRF: OTG port +0x00, host port +0x04 |
| SuperSpeed PHY | Type-C PHY | PIPE PHY 1, a different design |
| Port options | none | PIPE_GRF +0x100 up (USB3_0), +0x140 up (USB3_1) |
| Core setup, soft reset, xHCI start, interrupt moderation | | **Same logic** |

USBPHY_U3_GRF port control: bit 0 gives the GRF control of the port instead of the controller; bit 1 is suspend-not; [3:2] operating mode; [5:4] transceiver select; 6 termination select; 7 and 8 the D+ and D- pull-downs. Reset values are 0x0c52 (OTG) and 0x01d2 (host). For normal use, clear bit 0 so that the controller drives the PHY. Interrupt enable, state and clear are at +0x80, +0x84 and +0x88; port state is at +0xc0.

PIPE_GRF, second register of each controller (+0x104 for USB3_0, +0x144 for USB3_1), write-masked:

| Bits | Meaning |
|---|---|
| 0 | 1 disables the SuperSpeed port |
| 7 | Clock for the PIPE interface: 0 the PIPE PHY, 1 the USB 2.0 PHY |
| [11:8] | USB 2.0 port count, reset 1 |
| [15:12] | SuperSpeed port count, reset 1 |

[PROVISIONAL] For bit 7 the manual prints the value 0 for both choices; the meaning of 1 is inferred.

**First bring-up is USB 2.0 only**, on both controllers. While the core is in reset, set the SuperSpeed port count to 0, disable that port and take the interface clock from the USB 2.0 PHY. USB3_0 always runs this way, as it has no PIPE PHY. This leaves out PIPE PHY 1, whose PLL and tuning settings are [UNKNOWN] and must not be copied from other software. USB 2.0 carries the Wi-Fi adapter, the servo adapter and the CDC console.

### DMA ordering

This rule comes from our RK3399 board, where breaking it lost transfers. It applies to every DMA master here.

DMA memory is mapped Normal Non-cacheable and registers Device. Volatile accesses do not order one against the other. Therefore:

1. After writing descriptors or data, and before the doorbell: `dsb sy`.
2. After reading an ownership or cycle bit, and before reading the data it guards: `dsb osh`.
3. Zero a new buffer, then `dsb sy`, before giving its address to the device.
4. Remove cacheable aliases of the memory, or clean and invalidate them, before the first use.

The A55 reorders less than an A72 in many cases, so a missing barrier may pass tests here. Keep the barriers in the shared buffer type, where a driver cannot leave them out.

## GPIO and pin routing

Each bank has 32 pins in groups A to D. "L" registers hold pins 0-15 (A, B) and "H" registers hold pins 16-31 (C, D). **Every configuration register has a write mask in its high half.**

| L / H offset | Register |
|---|---|
| 0x00 / 0x04 | Output data |
| 0x08 / 0x0c | Direction, 1 output |
| 0x10 / 0x14 | Interrupt enable |
| 0x18 / 0x1c | Interrupt mask |
| 0x20 / 0x24 | Trigger type, 1 edge |
| 0x28 / 0x2c | Polarity, 1 high or rising |
| 0x30 / 0x34 | Both edges |
| 0x38 / 0x3c | Debounce |
| 0x50 / 0x58 | Interrupt state / raw state, 32 bits |
| 0x60 / 0x64 | Clear interrupt |
| 0x70 | Pin level, 32 bits |
| 0x78 | Version, 0x0101157c in the manual, 0x01000c2b on the silicon: see below |

A driver can tell the two GPIO generations apart by the version register. [VERIFIED-HW] On RK3566 silicon all five banks, 0 to 4, read `VER_ID = 0x01000c2b` with their clocks on. A driver accepts exactly this value and the manual's, prints the raw one, and leaves a bank with any other alone. [PROVISIONAL] The registers above are the same in the silicon's version: no bank has been written to yet. Read the first output back at the pin level. **VERIFY ON HARDWARE**.

The masked writes make a set or clear atomic, so no lock is needed around single pins. Write the output value before the direction.

Function muxes are 3-bit selectors at 4-bit spacing (bit 3 of each 4-bit slot reserved 0), four pins per register, write-masked. In PMU_GRF, GPIO0 A to D start at 0x00 in steps of 8, low four pins first. In SYS_GRF, GPIO1 A to D start at 0x00, GPIO2 at 0x20, GPIO3 at 0x40 and GPIO4 at 0x60, in the same order. Function 0 is GPIO. Pulls are 2-bit fields, eight pins per register: PMU_GRF+0x20 up for GPIO0, SYS_GRF+0x80 up for GPIO1-4; 0 none, 1 up, 2 down.

**Group select.** Many functions can appear on more than one pin group, M0, M1 or M2. The mux field connects the pin; a second field picks the group whose input reaches the controller. Set both. Fields are in SYS_GRF, write-masked, value = group number, reset 0:

| Register | Fields |
|---|---|
| 0x304 | I2C3 0, I2C4 2, I2C5 4 |
| 0x30c | SPI3 6, UART1 8, UART2 [11:10], UART3 12, UART4 14 |
| 0x310 | UART5 0, UART7 [5:4], UART9 [9:8] |

For UART2, values 2 and 3 route the console over USB data lines instead.

## I/O voltage selection

Each I/O domain has one bit per level, in two write-masked registers of PMU_GRF. The manual (Part 1, pages 207 to 210) gives the same order for every level:

| Register | Bits | Meaning when 1 | Reset |
|---|---|---|---|
| PMU_GRF+0x140 | 1 - 7 | VCCIO1 - VCCIO7 at 1.8 V | 0 |
| | 8 - 14 | VCCIO1 - VCCIO7 at 2.5 V | 0 |
| | 0 | VCCIO2's level comes from this register. 0: from pin GPIO0_A7 | 0 |
| PMU_GRF+0x144 | 1 - 7 | VCCIO1 - VCCIO7 at 3.3 V | 1 |
| | 8 - 14 | Test mode (IDDQ) of VCCIO1 - VCCIO7 | 0 |
| | 0 | Reserved | 1 |

PMUIO2 has its bits in PMU_GRF+0x148. Bit 0 of the first two registers is not PMUIO2.

[VERIFIED-HW] On the MicroDuck the loader leaves 0x54 and 0xab: VCCIO2, VCCIO4 and VCCIO6 at 1.8 V, and VCCIO1, VCCIO3, VCCIO5 and VCCIO7 at 3.3 V. Its stock kernel reports the same level for each of the seven supplies. A wrong selection can damage the pads. Check every bit of a domain before driving its pins, and do not write these registers.

## 40-pin header

Header signals are 3.3 V; 3.63 V is the absolute limit. Pins 3, 5, 27 and 28 have I2C pull-ups on the board. "f" is the mux function number.

| Pin | GPIO | Main use | Pin | GPIO | Main use |
|---|---|---|---|---|---|
| 1 | | 3.3 V | 2 | | 5 V |
| 3 | GPIO1_A0 | I2C3_SDA_M0 f1, UART3_RX_M0 f2 | 4 | | 5 V |
| 5 | GPIO1_A1 | I2C3_SCL_M0 f1, UART3_TX_M0 f2 | 6 | | Ground |
| 7 | GPIO3_C4 | UART7_TX_M1 f4, PWM14_M0 f1 | 8 | GPIO0_D1 | **UART2_TX_M0 f1, console** |
| 9 | | Ground | 10 | GPIO0_D0 | **UART2_RX_M0 f1, console** |
| 11 | GPIO3_A1 | | 12 | GPIO3_A3 | |
| 13 | GPIO3_A2 | | 14 | | Ground |
| 15 | GPIO3_B0 | | 16 | GPIO3_B1 | **UART4_RX_M1 f4** |
| 17 | | 3.3 V | 18 | GPIO3_B2 | **UART4_TX_M1 f4** |
| 19 | GPIO4_C3 | SPI3_MOSI_M1 f2 | 20 | | Ground |
| 21 | GPIO4_C5 | UART9_TX_M1 f4, SPI3_MISO_M1 f2 | 22 | GPIO3_C1 | |
| 23 | GPIO4_C2 | SPI3_CLK_M1 f2 | 24 | GPIO4_C6 | UART9_RX_M1 f4, SPI3_CS0_M1 f2 |
| 25 | | Ground | 26 | GPIO4_D1 | See below |
| 27 | GPIO4_B2 | **I2C4_SDA_M0 f1** | 28 | GPIO4_B3 | **I2C4_SCL_M0 f1** |
| 29 | GPIO3_B3 | **I2C5_SCL_M0 f4** | 30 | | Ground |
| 31 | GPIO3_B4 | **I2C5_SDA_M0 f4** | 32 | GPIO3_C2 | **UART5_TX_M1 f4** |
| 33 | GPIO3_C3 | **UART5_RX_M1 f4** | 34 | | Ground |
| 35 | GPIO3_A4 | | 36 | GPIO3_A7 | |
| 37 | GPIO1_A4 | | 38 | GPIO3_A6 | |
| 39 | | Ground | 40 | GPIO3_A5 | |

- **VERIFY ON HARDWARE**: pin 26. The schematic connects GPIO4_D1; Radxa's pin table says not connected. Do not use it.
- Pins 8 and 10 pass level shifters, as the SoC side is 1.8 V. **VERIFY ON HARDWARE** that they carry 1.5 Mbaud cleanly.
- Pins 27 and 28 connect through zero-ohm resistors that can instead route a USB 2.0 host pair. **VERIFY ON HARDWARE** which are fitted.

### Assignment for the robot

| Function | Port | Reason |
|---|---|---|
| Console | UART2_M0, pins 8/10 | Loader default |
| IMU | **I2C4_M0, pins 27/28** | Pull-ups fitted, no conflict |
| IMU, alternative | I2C5_M0, pins 31/29 | Needs external pull-ups |
| Servo bus | USB adapter on USB-C 2 | No turnaround timing in our kernel |
| Servo bus, direct | UART5_M1, pins 32/33, or UART4_M1, pins 18/16 | Needs an external buffer and a direction pin |

**I2C3 conflict.** The obvious header I2C, pins 3/5, is group M0 of I2C3. The Type-C controller of USB-C 2 is on group M1 of the same I2C3. One controller serves one group at a time, so an IMU on pins 3/5 excludes Type-C control. USB 2.0 host mode does not need Type-C control, but SuperSpeed orientation may. Use I2C4.

## Wi-Fi, Bluetooth and board control

**VERIFY ON HARDWARE: which wireless chip is fitted.** Planning assumed an AIC8800. The V1.11 schematic shows an AP6212 module (a Broadcom type), and Radxa says that the wireless part changed between revisions. Read the SDIO vendor and device ID before choosing a driver. Both need vendor firmware, which this repository does not ship. First bring-up should use a USB Wi-Fi adapter with our existing RTL8822BU driver.

SDIO is SDMMC1: data GPIO2_A3 to A6, command GPIO2_A7, clock GPIO2_B0. Bluetooth is UART1_M0 with flow control: RX GPIO2_B3, TX GPIO2_B4, RTS GPIO2_B5, CTS GPIO2_B6, all f2.

The control nets have misleading names. Several end in a GPIO2 pin name, but the schematic's SoC sheet connects them to GPIO0. The pad column is what a driver uses.

| Net | Pad | Direction |
|---|---|---|
| `WIFI_REG_ON_H_GPIO2_B1` | GPIO0_C0 | Output, high enables |
| `BT_REG_ON_H_GPIO2_B7` | GPIO0_C1 | Output, high enables |
| `WIFI_WAKE_HOST_H_GPIO2_B2` | GPIO0_B7 | Input |
| `BT_WAKE_HOST_H_GPIO2_C0` | GPIO0_B3 | Input |
| `HOST_WAKE_BT_H_GPIO2_C1` | GPIO0_B4 | Output |
| `WIFI_RESET` / `WIFI_IO` | GPIO0_D3 / GPIO0_D4 | [UNKNOWN] purpose |
| `USB3.0_EN_H` | GPIO0_C5 | Output, SuperSpeed orientation |
| `USER_LED2` | GPIO0_A0 | Output, green LED. Level **VERIFY ON HARDWARE** |
| `SDMMC0_DET_L` | GPIO0_A4 | Input, low with a card |
| `PMIC_INT_L` / `PMIC_SLEEP_H` | GPIO0_A3 / GPIO0_A2 | PMIC. Leave to the loader |

**VERIFY ON HARDWARE** every row against the live device tree of the board revision in hand before driving an output. A wrong output here can fight another driver.

The PMIC is an RK817 on I2C0 (GPIO0_B1 SCL, GPIO0_B2 SDA, f1). Its address is **VERIFY ON HARDWARE**. First bring-up must not write to it: it supplies the core and DRAM.

## Watchdog

Same DesignWare block as the RK3399: control 0x00 (enable 0, interrupt first 1), timeout exponent 0x04, counter 0x08, restart 0x0c (write 0x76), state 0x10, clear 0x14. The period is 2^(16 + n) counts of its clock, n 0 to 15; at 24 MHz the longest is about 89 s. It cannot be stopped once enabled. **VERIFY ON HARDWARE** whether the loader leaves it running.

## PWM

Four blocks of four channels, 0x10 apart, with the channel layout of the RK3399: counter 0x0, period 0x4, duty 0x8, control 0xc. Control bits: enable 0, mode [2:1] (1 continuous), active level of the duty 3 (1 high), inactive level 4, centre-aligned 5, lock 6, scaled clock 9, prescale [14:12], scale [23:16]. Periods and duties count the input clock. The version, 0x5c, reads 0x02120b34.

PWM8 is channel 0 of the block at 0xfe6f0000. PWM8_M0 is GPIO3_B1, function 5. The manual names no group select for it.

## TSADC

At 0xfe710000. Sensor 0 is the CPU's, sensor 1 the GPU's.

| Offset | Register |
|---|---|
| 0x00 | User control: clocks from the analogue part's power to a conversion's start [11:6] |
| 0x04 | Automatic control: enable 0, result form 1, sensor 0 on 4, sensor 1 on 5, shutdown polarity 8, running 16, period above the interrupt threshold in use 17, a shutdown went out 24 and 25 (write 1 to clear). No write mask |
| 0x08 / 0x0c | Interrupt enable / status |
| 0x20 / 0x24 | Result of sensor 0 / 1, 12 bits |
| 0x30, 0x34 / 0x40, 0x44 | Interrupt / shutdown threshold of each sensor |
| 0x60 / 0x64 | Interrupt / shutdown debounce |
| 0x68 / 0x6c | Period, normal / above the interrupt threshold |

With automatic control bit 1 set, a result is 4096 minus the code. Read that bit before converting.

**The code falls as the temperature rises.** From -40 °C, in steps of 5 °C: 2512, 2476, 2444, 2408, 2376, 2340, 2308, 2272, 2240 (0 °C), 2204, 2172, 2140, 2104, 2072 (25 °C), 2036, 2004, 1968, 1936, 1900 (50 °C), 1868, 1832, 1796, 1764, 1728 (75 °C), 1696, 1660, 1628, 1596, 1560 (100 °C), 1524, 1492, 1460, 1424, 1392 (125 °C). Interpolate between them.

The device tree of the MicroDuck also names per-chip trim values in the OTP. Their use is not specified here, so a reading without them can be some degrees off. Compare one with the stock system's.

[VERIFIED-HW] On the MicroDuck the loader leaves the block clocked and out of reset, but not converting: automatic control and both results were 0 in the fifteenth trial boot. A driver has to start it.

**Leave the shutdown off.** The shutdown threshold is 0 until somebody sets it, and any result in the inverted form is beyond that, so a wrong threshold or polarity can reset the board at the first conversion. To only read temperatures:

1. Check the clocks and resets, then that the interrupt enable register is 0. If it is not, write nothing, and do not trust a converter that already runs like that.
2. Set the clock select, CRU+0x1cc, to 0x1701: the crystal over 2, 12 MHz, for the sensors, and that over 24, 500 kHz, for the converter. The limits are 17 MHz and 700 kHz. [VERIFIED-HW] The loader leaves 0x1300, which is 24 MHz and 1.2 MHz, and with that no result ever came.
3. Hold all three resets, CRU+0x460 bits 1 and 2 and CRU+0x474 bit 7, for 20 us, release them and wait 20 us. Check the interrupt enable register again.
4. Set user control to 0xfc0, both periods to 250 clocks and both debounces to 4.
5. Set automatic control bits 1, 4 and 5. Keep bits 8 and 17 as the reset left them, and write 0 to bits 24 and 25.
6. Start the analogue part as below.
7. Set automatic control bit 0.
8. Wait 100 us, then for a code within the table in both results.

[VERIFIED-HW] This whole sequence gives results. In the nineteenth trial boot both came 231 us after the start: 0x8ac from sensor 0, code 1876 or 53.75 °C, and 0x898 from sensor 1, code 1896 or 50.625 °C. Automatic control then read 0x00030033, with no shutdown bit set. The two were not compared with the stock system's. In the eighteenth, the analogue part was started ahead of the periods and the sensors, without bit 1, the debounces or a user control other than the loader's 0xf00. Bit 16 showed that the converter ran, but both results stayed 0 for 50 ms.

[TRM] The analogue part has its own switches in SYS_GRF+0x600, all 0 after a reset: bandgap chopper 0, bandgap buffer 1, bandgap filter bypass 2, sensor 8. To start it, set bit 8, wait, set bits 0 to 2, wait for the bandgap, then enable the converter and give it 90 us before the first sample. The driver waits 20 us and 100 us. [VERIFIED-HW] The loader leaves it at 0, the running stock system at 0x107.

[TRM] The normal period is 0x10000 clocks after a reset, so a loader that never set it does not leave 0.

## Bring-up order

1. Keep the loader's console and print the MIDR, MPIDR, CNTFRQ and device tree memory map.
2. GIC distributor and redistributor checks, then the timer PPI.
3. Secondary cores through PSCI.
4. GPIO version printed and checked, then the LED.
5. SDMMC0 read-only.
6. USB-C 2 in USB 2.0 mode, then the servo adapter and Wi-Fi adapter.
7. I2C4 and the IMU identity.
8. USB-C 1 as a gadget, once the host port is stable.

## Open Unknowns & Active RE Frontier

- [UNKNOWN] The versions of I2C4 and I2C5 on the silicon. Settled by reading CON with their clocks on.
- [PROVISIONAL] The GPIO registers of version 0x01000c2b. Settled by the first output that reads back at the pin level.
- [UNKNOWN] Fitted wireless chip of the ZERO 3W. Settled by the SDIO ID on the board.
- [UNKNOWN] PIPE PHY 1 setup for SuperSpeed. Settled by a manual chapter or by reading the registers after a loader has started the port.
- [UNKNOWN] ITS table memory attributes. Not needed without PCIe.
- [PROVISIONAL] GICR base, affinity layout and PIPE clock select value. Settled by the first console log.
- [PROVISIONAL] SDMMC clock phases above 25 MHz. Settled by a tuning run on the board.
- [UNKNOWN] Reserved DRAM, PMIC address, LED level, loader watchdog state, and header pins 26 to 28 as fitted.

## Revision Log

- 2027-01-01 · r20 · Linked the VEPU540 card for the bits of PD_RKVENC.
- 2027-01-01 · r19 · Linked the VEPU121 card for the bits of PD_RGA.
- 2027-01-01 · r18 · The crystal's two spans, which confirm the time of a byte and the GPLL / 37 as the clock of a servo bus.
- 2027-01-01 · r17 · The three GPLL clocks of a UART are verified, with the time that the port takes for a byte. The fractional divider was not wrong on the undivided GPLL: r16 misread that time.
- 2027-01-01 · r16 · The TSADC's sequence is verified. Three more ways to 1 Mbaud from the GPLL, and the wrong rate of the fractional divider on the undivided GPLL.
- 2027-01-01 · r15 · The TSADC is set up before its analogue part starts, with the inverted form, a longer start and the debounces.
- 2027-01-01 · r14 · A converter that runs with its interrupts or shutdown enabled is not trusted.
- 2027-01-01 · r13 · The TSADC's clock limits, its three resets, both periods and the stock analogue setting; 16 MHz for a UART from the GPLL.
- 2027-01-01 · r12 · Added the upper bits of the TSADC's automatic control, its analogue switches and the reset value of its period, from the TRM, and its analogue reset to the steps that start it.
- 2027-01-01 · r11 · Recorded that the MicroDuck's loader leaves the TSADC clocked but not converting. Added how to start it without its shutdown.
- 2027-01-01 · r10 · Recorded that the masked `wfi` sleeps on the silicon. Added that the boot looks at the NPU through the PMU and CRU only, and that 0xfdeb0000 is the RGA.
- 2027-01-01 · r9 · Recorded the entry level, EL2, and that a `wfe` after a spinlock does not sleep on the silicon, with the rule for a masked `wfi`.
- 2027-01-01 · r8 · Recorded the first enumeration of the MicroDuck's Wi-Fi card by MakepadOS: CMD11 works, with the common ID, CCCR bytes, block limits and untuned clock phases.
- 2027-01-01 · r7 · Added the MicroDuck's Wi-Fi card on SDMMC1: its R4, its bus state and its seven function IDs.
- 2027-01-01 · r6 · Added the silicon's GPIO version, 0x01000c2b, and its I2C3 version, 4. Both are now accepted beside the manual's, and no others.
- 2027-01-01 · r5 · Only the manual's GPIO version may be written to until the silicon's value is known. Only I2C3 may report another version than 3.
- 2027-01-01 · r4 · Added the I/O voltage selection from the TRM, with the MicroDuck's reading. The GPIO and I2C versions of its silicon differ from the manual's.
- 2026-12-31 · r3 · Added the eMMC's clock gates and resets, and those of its bus, from the TRM.
- 2026-12-31 · r2 · Added the PWM and TSADC registers, their clocks and resets, and the temperature codes, from the TRM.
- 2026-12-29 · r1 · Initial Stage A map from the TRM and the V1.11 schematic. No hardware observation yet.
