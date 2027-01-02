---
doc_id: dho900.rk3399-soc-io-map
platform: dho900
last_verified: 2026-12-29
revision: 7
confidence: COMMUNITY-RE
upstream_baseline: "MakepadOS b15883ea72, DHO924S board drivers"
applies_to: "Rigol DHO924S with RK3399 and XC7Z015"
---

# RK3399 host registers and DHO924S board wiring

[DT-VERIFIED] The I/O aperture is 0xF800_0000 through 0xFFFF_FFFF inclusive (128 MiB). Map it Device-nGnRnE. Below, addresses are physical unless a register is explicitly relative. Baselines are the landed MakepadOS board drivers and the public RK3399 base DTSI at Linux `2800868f6322`.

| Reserved region | Start | Length | Ownership |
|---|---|---|---|
| ramoops | 0x0011_0000 | 0x000e_0000 | Warm crash record, separate from the 64 KiB live console ring |
| ITS LPI area 0 | 0x0240_0000 | 0x0010_0000 | Interrupt state |
| Secure RAM | 0x0840_0000 | 0x01e0_0000 | BL31 and trusted OS |
| ITS LPI area 1 | 0x0a30_0000 | 0x0018_0000 | Interrupt state |

Subtract the live DT reservations as well. GICD at 0xfee00000 spans 64 KiB, GICR at 0xfef00000 spans 0xc0000. Match the redistributor to MPIDR affinity. Install vectors, wake the redistributor and configure the timer PPI before enabling IRQ delivery. The kernel uses a 10 ms architectural tick. The legacy GICC/GICH/GICV regions in the tree are 0xfff00000, 0xfff10000 and 0xfff20000.

## Register windows and board pins

| Unit | Base addresses in controller-number order |
|---|---|
| PMU / PMUGRF / PMUCRU / CRU / GRF | 0xff310000 / 0xff320000 / 0xff750000 / 0xff760000 / 0xff770000 |
| GPIO0–4 | 0xff720000, 0xff730000, 0xff780000, 0xff788000, 0xff790000 |
| SPI0–5 | 0xff1c0000, 0xff1d0000, 0xff1e0000, 0xff350000, 0xff1f0000, 0xff200000 |
| I2C0–8 | 0xff3c0000, 0xff110000, 0xff120000, 0xff130000, 0xff3d0000, 0xff140000, 0xff150000, 0xff160000, 0xff3e0000 |
| UART0 / UART2 | 0xff180000 panel, 0xff1a0000 console fallback. Resolve chosen stdout alias first |
| TSADC / PWM / DW-WDT | 0xff260000 / 0xff420000 / 0xff848000 |
| DW-MMC / GMAC | 0xfe320000 / 0xfe300000 |
| Crypto0 / Crypto1 | 0xff8b0000 / 0xff8b8000 (16 KiB each; Crypto v1 TRNG) |

CRU clock select/gate/reset arrays begin at 0x100/0x300/0x400. PMUCRU equivalents are at 0x80/0x100/0x110. A CRU or GRF hiword write supplies changed bits in [31:16] and new values in [15:0]. Clock-gate 1 disables a clock; reset 1 asserts reset. GPIO banks use ordinary read-modify-write with one serialised owner. Program the output latch before direction. Each bank has four eight-bit groups A–D. GPIO0/1 pinmux uses PMUGRF; GPIO2–4 uses GRF.

| Signal | GPIO | Initial state |
|---|---|---|
| fan_power | GPIO4_A5 | output high |
| beeper | GPIO4_A3 | output low |
| backlight_en | GPIO1_C2 | output low |
| panel_reset | GPIO1_C4 | output low |
| touch_irq | GPIO4_A6 | input |
| touch_reset | GPIO4_A7 | output low |
| pcie_perst_n | GPIO2_C2 | output low |
| gmac_phy_reset | GPIO3_B7 | output low |
| pll_sdio | GPIO0_A2 | output low |
| pll_sclk | GPIO0_A3 | output low |
| pll_le | GPIO0_A6 | output high |
| afe_sclk | GPIO2_B3 | output low |
| afe_mosi | GPIO2_B2 | output low |
| afe_miso | GPIO2_B1 | input |
| afe_cs0 | GPIO2_B4 | output high |
| afe_cs1 | GPIO2_A2 | output high |
| afe_cs2 | GPIO2_A5 | output high |
| afe_cs3 | GPIO2_A4 | output high |
| dac_range0 | GPIO4_D1 | output low |
| dac_range1 | GPIO4_D2 | output low |
| dac_range2 | GPIO4_D5 | output low |
| dac_range3 | GPIO4_D6 | output low |
| afg0 | GPIO3_D2 | output low |
| afg1 | GPIO3_D3 | output low |
| afg2 | GPIO3_D4 | output low |
| afg3 | GPIO3_D5 | output low |
| afg4 | GPIO3_D6 | output low |
| la_probe_detect | GPIO3_D0 | input |
| hw_rev0 | GPIO0_A4 | input |
| hw_rev1 | GPIO0_B0 | input |
| hw_rev2 | GPIO0_B3 | input |
| hw_rev3 | GPIO0_B4 | input |
| fg_m2c_gpio | GPIO4_C5 | input |

GPIO IRQ setup masks the bit, disables it, selects edge/level and polarity, clears a stale edge with EOI, then enables and unmasks. UART registers are spaced four bytes apart; DLAB selects the divisor behind offsets 0x00/0x04. UART0 uses 24 MHz, divisor one, 1.5 Mbaud 8N1. SPI1 clocks the FPGA monitor in mode 0, eight-bit frames at 10 MHz. Send the slot most significant byte first. The RK3x I2C master accepts batches of up to 32 bytes per count update. Wait for START, move bytes on MBTF/MBRF, handle NAK, then STOP. RK808 at 0x1b and the SYR regulators at 0x40/0x41 are power-system devices.

## Cooling, watchdog and card

Program TSADC with AUTO_EN clear. At 750 kHz the normal/hot sample periods are 187500/37500 clocks. Set both debounce counts to four and write code 677 at 0x40/0x44. Clear pending causes. Route both channels through INT_EN bits 8/9 to CRU, select sources through AUTO_CON bits 4/5, and enable automatic conversion last. The fan supply is independent of the backlight PWM. PWM0 uses a 25 µs period. Drive the beeper via GPIO4_A3.

The DW watchdog uses TORR (0x04) for initial and reload exponent, current count at 0x08, and restart value 0x76 at 0x0c. Set CR bit 0 for reset on expiry. Derive the achieved period from measured PCLK and exponent; continue servicing it through safe-mode waits and leave the recovery path armed on handoff.

DW-MMC uses polled PIO and four data lines. Initialise with CMD0, CMD8, repeated ACMD41 to ready, CMD2/3/9/7, ACMD6, and CMD16 for byte-addressed cards. Single/multiple read CMD17/18, write CMD24/25. Wait for command, data and auto-stop completion; propagate timeout or CRC error. Stock partitions use 512-byte sectors. At LBA 8192, read the PARM magic and little-endian text length, then resolve the mtdparts offsets relative to the parameter block.

| Stock area | Absolute LBA | Length in sectors |
|---|---|---|
| misc | 32768 | 0x2000 |
| boot | 122880 | 0x10000 |
| recovery | 188416 | 0x20000 |
| OOS data | 516096 | Described separately by boot arguments |
| rigol | 5047360 | Verify start when listed |

Reject overlaps, malformed ranges and mismatched stock landmarks. Only an explicitly verified `makepad` extent can back a writable store. One store block is eight sectors. Never translate a request crossing the extent into a partial write.

## PCIe and DMA

The AXI window starts at 0xf8000000, APB at 0xfd000000. Outbound region zero provides 32 MiB configuration space. Thirty 1 MiB memory windows start at 0xfa000000. Root configuration is APB +0x800000, core management +0x900000 and address translation +0xc00000. Assert PERST# on GPIO2_C2, enable PHY/clocks, initialise the root complex and translations, provide stable reference clock for at least 100 ms before releasing reset, then train Gen1 before retraining to Gen2 x2. **Link-up requires BASIC_STATUS1 (APB +0x48) bits [21:20] both set.** Inspect LTSSM and negotiated lane/speed before probing.

Enumerate the endpoint 10ee:7022 at bus 1, device 0, function 0. Size and align BARs in the memory aperture, then enable memory decode and bus mastering. The reference allocation puts BAR0 at 0xfa000000 (64 KiB DMA engine) and BAR1 at 0xfa010000 (32 KiB instrument registers). Discover assignments on every new enumeration.

| BAR0 window | Purpose |
|---|---|
| 0x0000 / 0x1000 | H2C / C2H channel registers, channel stride 0x100 |
| 0x2000 / 0x3000 | Interrupt controller / configuration and identifiers |
| 0x4000 / 0x5000 / 0x6000 | H2C / C2H scatter-gather channels / common control |

Each descriptor is 32 bytes with control, byte length, source, destination and next pointer. Descriptor magic 0xad4b in the high halfword, stop/completion/EOP bits 0/1/4. The driver splits transfers into at most 4 MiB per descriptor. Publish the chain to DMA before writing the first descriptor address and RUN. For C2H streaming validate write-back magic 0x52b4, EOP and length. Quiesce engines and wait for ownership to return before releasing buffers, unmapping BARs, disabling bus mastering and holding PERST# during a new FPGA boot.

## GMAC and RAM handoff

GMAC uses RMII, PHY address zero, external 50 MHz reference and active-low GPIO3_B7 reset (10 ms low, 50 ms settle). GRF CON5 is **0xff77c214**, CON6 **0xff77c218**. CON5 [11:9] = 4 selects RMII, bit 6 enables its mode, [5:4] encode speed settings; CON6 carries RX/TX delay fields. The landed boot driver writes 0x161e to the lower half of CON6. Clause 22 MDIO uses MAC +0x10 for address/operation and +0x14 for data. Poll busy before and after each access and resolve negotiated speed/duplex before enabling packets.

The DMA engine is MAC +0x1000. Descriptor rings contain 16-byte enhanced descriptors. Map packet memory and descriptors with consistent DMA attributes, set ownership last with a release barrier and consume only returned descriptors. The safe responder validates an authorised complete RAM image, prepares a disjoint destination before acknowledgement and can repeat a prior verdict for a retransmission. Drain TX, stop both DMA directions, disable timer/GIC delivery, park secondary CPUs and finalise pstore. Clean source/destination and FDT cache ranges and invalidate instructions. The identity-mapped trampoline copies to RAM and enters with the original physical FDT in x0. Reset if DMA or secondaries cannot quiesce.

For a warm handoff, the live 64 KiB console ring remains separate from the persistent ramoops area. Fault handling appends opportunistically, finishes the record and cleans the cache over the persistent area. A successful handoff increments the epoch and accumulates elapsed milliseconds before cleaning that same range. The next kernel reads the baton before opening a new record. [Persistent console](../../../kernel/src/arch/arm64/board/rk3399/pstore_console.rs) · [RAM handoff](../../../kernel/src/arch/arm64/board/rk3399/kexec.rs)

The boot watchdog starts at its longest range during calibration. Read its current count twice across 1 ms and measure the same interval on the architectural counter. Convert the delta to PCLK, choose the smallest exponent from 0 to 15 for which 2^(16 + exponent) ticks meets the 25 s request, and reload. If the longest period falls short, report its actual duration. Once started, the watchdog requires continued reloads until reset. A stopped watchdog or empty timing measurement triggers reset. For SD transfer the boot driver bounds its input clock at 200 MHz and requests 25 MHz. [Boot sequence](../../../kernel/src/arch/arm64/board/rk3399/rk3399_boot.rs)

## Display and USB host

VOPB at 0xff900000 drives HDMI; VOPL at 0xff8f0000 drives the JD9365 panel through DSI at 0xff960000. Set window base, stride, mode and full timings, then write REG_CFG_DONE at offset zero. Shadow state is latched at frame start. The panel is 1024×600, four DSI lanes, RGB888, video burst, 68 MHz pixel clock. H front/sync/back are 20/20/20, V are 30/4/10. Configure D-PHY and LP commands, apply the board panel table, issue DCS sleep-out then display-on, switch to video before enabling the backlight.

HDMI at 0xff940000 uses byte registers at four-byte spacing. Read HPD and EDID through DDC, choose an advertised mode, set frame composer, then the board-specific TMDS PHY. CEA VIC 16 uses 148.5 MHz.

[DT-VERIFIED] HDMI power, clocks and resets. The DW-HDMI sits in power domain PD_HDCP, a child of PD_VIO. Power it up with PMU_PWRDN_CON (PMU +0x14) bit 24 and wait for PMU_PWRDN_ST (+0x18) bit 24 to read 0; take it out of bus idle with PMU_BUS_IDLE_REQ (+0x60) bit 22 and wait for bit 22 to clear in both the idle status (+0x64) and acknowledge (+0x68). PD_VIO is bit 20 and PD_VO bit 21; the VIO, VOPB and VOPL bus-idle bits are 17, 18 and 19. In CRU_CLKGATE_CON11, clk_hdmi_sfr is bit 0, clk_hdmi_cec bit 1 and aclk/hclk/pclk_hdcp_pre bits 3–5 (bit 6 is clk_vop0_pwm, not an HDMI clock). In CRU_CLKGATE_CON29, pclk_hdmi_ctrl is bit 6, pclk_vio_grf bit 12 and the PD_HDCP NoC/AHB/APB clocks lie in bits 3–11; ungate the whole low field 0x1fff. Make no HDMI register access until PD_VIO and PD_HDCP are powered, the four bus-idle bits are clear, CLKGATE_CON11 & 0x39 is 0 and CLKGATE_CON29 bits 6 and 12 are 0: an access to an unpowered or unclocked block stalls the bus. CRU_SOFTRST_CON17 bits 2, 6 and 8 reset VOPB's axi, ahb and dclk (VOPL's are 3, 7 and 9); pulse them before VOPB is first programmed. GRF_SOC_CON20 (GRF +0x6250) bit 6 selects the VOP feeding HDMI: 0 is VOPB.

[DT-VERIFIED] The HDMI DDC pins GPIO4_C0/C1 are shared with I2C3 (0xff130000). In GRF_GPIO4C_IOMUX (GRF +0xe028) function 3 routes them to the DW-HDMI DDC master and function 1 to I2C3; GPIO4_C2's PWM0 field at bits 5:4 must be preserved. The DDC master carries only register-style transfers (E-DDC/EDID), so DDC/CI is refused on it; DDC/CI would need the pins on I2C3. I2C5 (0xff140000) is on GPIO3_B2/B3, not on these pins.

### HDMI transmitter bring-up

Sources: RK3399 TRM part 1 (CRU, GRF), part 2 chapter 5 (HDMI) and part 3 chapter 3 (VOP); NXP application note AN4671, the public description of the driver-level registers of the same Synopsys PHY family. First measured on a DHO924S on 2026-12-24 with a monitor attached: HPD, EDID, VPLL at 148.5 MHz, VOPB frame starts and the PHY's I2C all work; the PHY's PLL did not lock with SVSRET at 0.

[COMMUNITY-RE] Hot-plug detection. HPD is a pad of the TMDS PHY, not a GPIO, so it has no IOMUX. PHY_STAT0 bit 1 follows it only while the comparator is on (PHY_CONF0 bit 2, ENHPDRXSENSE). TRM 5.6.2 makes writing that bit the first step, before HPD is read. MC_PHYRSTZ is active high on this PHY generation and comes out of reset set, so the PHY is held in reset and its I2C slave does not answer. Idle state, at start, after an unplug and after a failed mode set: MC_PHYRSTZ = 0, PHY_CONF0 = 0x06 (ENHPDRXSENSE and SELDATAENPOL; PDDQ and TXPWRON clear). [VERIFIED-HW] A plugged monitor raises HPD and all four RX_SENSE bits (PHY_STAT0 = 0xf2) and answers DDC in this state.

[COMMUNITY-RE] Mode set, TRM 5.6.5. The PHY's PLL multiplies the pixel clock, so VOPB runs on the new timing first. Then, in order:

1. MC_PHYRSTZ = 1, PHY_CONF0 = 0x16 (idle plus PDDQ, SVSRET 0).
2. Frame composer, video packetizer (VP_PR_CD = 0x40, VP_CONF = 0x46) and sampler (TX_INVID0 = 1, RGB 4:4:4 8-bit).
3. PHY_CONF0 = 0x36 (SVSRET 1), and after 1 ms MC_PHYRSTZ = 0 and PHY_CONF0 = 0x26. The PHY's registers answer only out of reset and out of PDDQ.
4. PHY registers through the PHY I2C master, slave 0x69: address, data high, data low, operation 0x10, then wait for done or error in IH_I2CMPHY_STAT0. Operation 0x01 reads a register back.
5. Clear MC_LOCKONCLOCK, PHY_CONF0 = 0x2e (TXPWRON), then wait for PHY_STAT0 bit 0 (PLL lock), at most 20 ms. The i.MX 6 data sheet (HDMI module timing) gives the same PHY family 133 µs at 340 MHz to 3.35 ms at 13.5 MHz from TX_PWRON to TX_READY.
6. MC_CLKDIS = 0x78 (pixel and TMDS clocks on), MC_SWRSTZ = 0xfd, and FC_VSYNCINWIDTH written again: the frame composer takes its settings over with a write after the TMDS clock is on.

[PROVISIONAL] SVSRET. PHY_CONF0 bit 5 is the PHY's SVSRET signal, reset value 0. TRM 5.6.5 step 1 calls it SVSRET_MODEZ and sets it to 0, with PDDQ 1 and TX_PWRON 0, to power the PHY down. The Z suffix marks an active-low signal, as in fc_invidconf's DVI_modez, so 0 is taken as the retention mode and 1 as normal operation. The TRM never states when to set it to 1; raising it before reset ends, so that the PHY resets in normal operation, is this document's choice. The first live attempt left it 0 throughout: the PHY's registers and HPD worked and the PLL did not lock.

PHY_TST0 (0x3001) bit 5, TESTCLR, resets to 0, and neither TRM step B nor D writes it. The TESTCLR pulse the TRM asks for elsewhere belongs to the MIPI D-PHY. PHY_TST0 is left alone.

MC_LOCKONCLOCK (0x4006) bits: 6 pixel clock, 5 TMDS clock, 4 pixel repetition clock, 3 I2S, 2 SPDIF, 0 CEC. Each is set when the clock is seen and stays set until 1 is written to it, so a value read without clearing first says nothing about the present. The 0x4d of the first live attempt is pixel, I2S, SPDIF and CEC; it already read 0x4d before VOPB was programmed. The TMDS clock comes from the PHY's PLL, so bit 5 stays 0 until that runs.

FC_INVIDCONF bit 3 is 0, DVI mode: RGB pixels without data islands. HDMI mode would owe the sink an AVI InfoFrame.

[COMMUNITY-RE] TMDS PHY PLL settings: TRM table 5-6, rows with 8-bit colour and no pixel repetition. The table prints each register bit by bit. CPCE_CTRL (0x06) is prep_div [14:13], tmdsmhl_cntrl [12:11], opmode [10:9], fbdiv2_cntrl [8:6], fbdiv1_cntrl [5:4], ref_cntrl [3:2] and n_cntrl [1:0]. CURRCTRL (0x10) is prop_cntrl [5:3] and int_cntrl [2:0]. GMPCTRL (0x15) is gmp_cntrl [1:0]. The HDMI 1.4 rows fall in four bands:

| Pixel clock rows | fbdiv2 / fbdiv1 / n | CPCE_CTRL | prop / int | CURRCTRL | GMPCTRL |
|---|---|---|---|---|---|
| 25.175–44.9 MHz | 2 / 3 / 3 | 0x00b3 | 3 / 0 | 0x0018 | 0 |
| 49.5–90 MHz | 1 / 3 / 2 | 0x0072 | 5 / 0 | 0x0028 | 1 |
| 94.5–182.75 MHz | 1 / 1 / 1 | 0x0051 | 7 / 0 | 0x0038 | 2 |
| 185.625–340 MHz | 1 / 0 / 0 | 0x0040 | 7 / 0 | 0x0038 | 3 |

74.25 MHz is in the second band, 148.5 MHz in the third and 297 MHz in the fourth. [PROVISIONAL] A clock between two bands takes the upper band. A clock under 25 MHz, the TMDS minimum, is refused, as it needs pixel repetition.

[PROVISIONAL] TMDS PHY driver settings. The RK3399 TRM does not describe these registers. The fields and formulas are AN4671's, the 0.5 V swing is the middle of its 0.4–0.6 V range, and the board is taken to have 50 ohm lines. The values are calculated, not measured on this board.

- TXTERM (0x19) bits 2:0, n: source termination R = 50 / (1 − n / 8) ohm for n = 0–6; 7 is open.
- VLEVCTRL (0x0e): data level [9:5], clock level [4:0]. The level follows the line's low voltage V_LO. AN4671 table 8 pairs 2.800 V with level 19 and 2.675 V with level 10.
- CKSYMTXCTRL (0x09): override 15, tx_symon 3, tx_traon 2, tx_trbon 1, ck_symon 0. No pre-emphasis is 0x8009.
- Without pre-emphasis V_LO = 3.3 − V_swing − V_swing × 50 / (2 R), and V_HI = V_LO + V_swing.

| Pixel clock | Source termination | V_HI / V_LO | TXTERM | VLEVCTRL | CKSYMTXCTRL |
|---|---|---|---|---|---|
| up to 165 MHz | open | 3.300 / 2.800 V | 7 | 19 × 33 = 0x0273 | 0x8009 |
| above 165 MHz | 100 ohm | 3.175 / 2.675 V | 4 | 10 × 33 = 0x014a | 0x8009 |

Up to 165 MHz HDMI asks for a high level at the 3.3 V supply and a low level of 2.7–2.9 V, hence the open termination. CKCALCTRL (0x05) and PLLPHBYCTRL (0x13) are described in neither source: they keep their reset values (both read 0x0000 on a DHO924S) and are only logged. If a sink shows no picture although the PHY locks, these driver settings are the first suspect.

[PROVISIONAL] VOPB output mode. DSP_CTRL0 [3:0] = 0 packs 24-bit RGB into bits 23:0 of the 30-bit output bus; 15 gives each colour ten bits in a lane of its own (TRM part 3, figure 3-15). VOPB feeds HDMI up to 10 bits a colour, so the transmitter's lanes are taken to be the ten-bit ones, and HDMI uses 15. Swapped or banded colours on a stable picture would point here. The window format 0 is ARGB8888, the byte order the GPU writes.

[COMMUNITY-RE] CRU_SOFTRST_CON16 bit 4 resets the HDMI controller and bit 5 the HDCP block. Both must read 0 before any HDMI register access.

When the PLL does not lock, the kernel logs three `[hdmi] no lock` lines: the controller's PHY and clock state taken while the PHY was still powered, PHY registers 0x00–0x1f, and the pixel clock's path (VPLL, CLKSEL_CON49, CLKGATE_CON10, GRF_SOC_CON20, VOPB).

The kernel logs `[hdmi]` lines when detection starts and at each attach, failure, mode request and unplug: HPD, PHY lock, the reset and power bits, the VPLL rate reached and the PHY registers read back. [HDMI bring-up](../../../kernel/src/arch/arm64/board/rk3399/dho900_display.rs)

Mali-T860 MP4 at 0xff9a0000 reports product 0x0860. Reset, wait for reset-complete, power L2 then tiler/shaders selected by PRESENT masks, and wait for READY before enabling work.

DWC3 at 0xfe800000 is OTG, 0xfe900000 hosts the front USB-A port. Read GSNPSID, reset core and PHY interfaces, configure UTMI+ 16-bit and PIPE, then GCTL port capability [13:12] = 1. Discover xHCI capability length, halt/reset it, wait for CNR clear and power ports. Acknowledge only observed change bits in PORTSC.

The device tree of a DHO924S asks for these settings on both controllers: GUSB2PHYCFG bit 30 clear (the USB 2 PHY gives the core no free-running clock), GUSB3PIPECTL bit 18 clear (no delayed PIPE power change), GUCTL1 bits 16 and 17 set (no park mode at high and SuperSpeed) and GUCTL1 bit 28 set (no line-state check between transmitted packets). [VERIFIED-HW] With a high-speed device on the front port, commands and a port reset complete with these settings and also with bit 30 set. The controller answers a command within 1 to 3 us of its doorbell, so a driver's first look at the event ring often meets the event half written: read the TRB's control word before the rest.

## Register and field index

Offsets and masks below are hexadecimal. Within each device the register names follow the cited clean-room source. Base constants are physical addresses; other addresses are relative to the indicated block. Counts and timings retain the units in their names.

### Clock, reset and GRF

[Register definitions](../../../platforms/rk3399/drivers/rk3399_soc/src/cru_grf.rs)

| Symbol | Value |
|---|---|
| CRU_BASE | 0xff760000 |
| PMUCRU_BASE | 0xff750000 |
| GRF_BASE | 0xff770000 |
| PMUGRF_BASE | 0xff320000 |
| PMU_BASE | 0xff310000 |
| CRU_CLKSEL_CON0 | 0x100 |
| CRU_CLKGATE_CON0 | 0x300 |
| CRU_SOFTRST_CON0 | 0x400 |
| CRU_CLKSEL_COUNT | 0x6c |
| CRU_CLKGATE_COUNT | 0x23 |
| CRU_SOFTRST_COUNT | 0x15 |
| PMUCRU_CLKSEL_CON0 | 0x80 |
| PMUCRU_CLKGATE_CON0 | 0x100 |
| PMUCRU_SOFTRST_CON0 | 0x110 |
| PMUCRU_CLKSEL_COUNT | 0xc |
| PMUCRU_CLKGATE_COUNT | 0x3 |
| PMUCRU_SOFTRST_COUNT | 0x2 |
| GRF_GPIO2A_IOMUX | 0xe000 |
| GRF_GPIO2A_P | 0xe040 |
| GRF_IO_VSEL | 0xe640 |
| GRF_SOC_CON0 | 0xe200 |
| PMUGRF_GPIO0A_IOMUX | 0x0 |
| PMUGRF_GPIO0A_P | 0x40 |
| PMUGRF_SOC_CON0 | 0x180 |

### GPIO banks

[Register definitions](../../../platforms/rk3399/drivers/rk3399_soc/src/gpio.rs)

| Symbol | Value |
|---|---|
| GPIO_BASES | 0xff720000, 0xff730000, 0xff780000, 0xff788000, 0xff790000 |
| SWPORTA_DR | 0x0 |
| SWPORTA_DDR | 0x4 |
| INTEN | 0x30 |
| INTMASK | 0x34 |
| INTTYPE_LEVEL | 0x38 |
| INT_POLARITY | 0x3c |
| INTSTATUS | 0x40 |
| RAW_INTSTATUS | 0x44 |
| DEBOUNCE | 0x48 |
| PORTA_EOI | 0x4c |
| EXT_PORTA | 0x50 |
| LS_SYNC | 0x60 |

### DW UART

[Register definitions](../../../platforms/rk3399/drivers/rk3399_soc/src/uart.rs)

| Symbol | Value |
|---|---|
| UART0_BASE | 0xff180000 |
| UART2_BASE | 0xff1a0000 |
| UART_CLK_HZ | 0x16e3600 |
| RBR_THR_DLL | 0x0 |
| IER_DLH | 0x4 |
| IIR_FCR | 0x8 |
| LCR | 0xc |
| MCR | 0x10 |
| LSR | 0x14 |
| USR | 0x7c |
| TFL | 0x80 |
| RFL | 0x84 |
| SRR | 0x88 |
| LCR_DLAB | 0x80 |
| LCR_8N1 | 0x3 |
| FCR_ENABLE_RESET | 0x7 |
| LSR_DR | 0x1 |
| LSR_OE | 0x2 |
| LSR_PE | 0x4 |
| LSR_FE | 0x8 |
| LSR_BI | 0x10 |
| LSR_THRE | 0x20 |
| USR_BUSY | 0x1 |
| FIFO_DEPTH | 0x40 |

### RK3x I2C and board regulators

[Register definitions](../../../platforms/rk3399/drivers/rk3399_soc/src/i2c.rs)

| Symbol | Value |
|---|---|
| I2C0_BASE | 0xff3c0000 |
| I2C2_BASE | 0xff120000 |
| CON | 0x0 |
| CLKDIV | 0x4 |
| MRXADDR | 0x8 |
| MRXRADDR | 0xc |
| MTXCNT | 0x10 |
| MRXCNT | 0x14 |
| IEN | 0x18 |
| IPD | 0x1c |
| FCNT | 0x20 |
| TXDATA0 | 0x100 |
| RXDATA0 | 0x200 |
| CON_EN | 0x1 |
| CON_MOD_TX | 0x0 |
| CON_MOD_TRX | 0x2 |
| CON_MOD_RX | 0x4 |
| CON_START | 0x8 |
| CON_STOP | 0x10 |
| CON_LASTACK | 0x20 |
| CON_ACTACK | 0x40 |
| IPD_MBTF | 0x4 |
| IPD_MBRF | 0x8 |
| IPD_START | 0x10 |
| IPD_STOP | 0x20 |
| IPD_NAKRCV | 0x40 |
| IPD_ALL | 0x7f |
| ADDR_VALID_LOW | 0x1000000 |
| FIFO_BYTES | 0x20 |
| ADDR | 0x1b |
| DCDC_EN_REG | 0x23 |
| LDO_EN_REG | 0x24 |
| BUCK1_ON_VSEL | 0x2f |
| BUCK2_ON_VSEL | 0x33 |
| LDO1_ON_VSEL | 0x3b |
| DEVCTRL_REG | 0x4b |
| BUCK_MIN_UV | 0xadf34 |
| BUCK_STEP_UV | 0x30d4 |
| BUCK_SEL_MAX | 0x3f |
| ADDR_SYR827 | 0x40 |
| ADDR_SYR828 | 0x41 |
| VSEL0 | 0x0 |
| VSEL1 | 0x1 |
| CONTROL | 0x2 |
| ID1 | 0x3 |
| ID2 | 0x4 |
| MONITOR | 0x5 |
| VSEL_BUCK_EN | 0x80 |
| VSEL_NSEL_MASK | 0x3f |
| MIN_UV | 0xadf34 |
| STEP_UV | 0x30d4 |

### SPI controller

[Register definitions](../../../platforms/rk3399/drivers/rk3399_soc/src/spi.rs)

| Symbol | Value |
|---|---|
| SPI1_BASE | 0xff1d0000 |
| CTRLR0 | 0x0 |
| CTRLR1 | 0x4 |
| ENR | 0x8 |
| SER | 0xc |
| BAUDR | 0x10 |
| TXFTLR | 0x14 |
| RXFTLR | 0x18 |
| TXFLR | 0x1c |
| RXFLR | 0x20 |
| SR | 0x24 |
| IPR | 0x28 |
| IMR | 0x2c |
| ISR | 0x30 |
| RISR | 0x34 |
| ICR | 0x38 |
| DMACR | 0x3c |
| TXDR | 0x400 |
| RXDR | 0x800 |
| CTRLR0_DFS_8BIT | 0x1 |
| CTRLR0_SCPH | 0x40 |
| CTRLR0_SCPOL | 0x80 |
| CTRLR0_BHT_8BIT | 0x2000 |
| CTRLR0_XFM_TR | 0x0 |
| CTRLR0_OPM_MASTER | 0x0 |
| SR_BUSY | 0x1 |
| SR_TF_FULL | 0x2 |
| SR_TF_EMPTY | 0x4 |
| SR_RF_EMPTY | 0x8 |
| FIFO_DEPTH | 0x20 |

### TSADC, PWM and watchdog

[Register definitions](../../../platforms/rk3399/drivers/rk3399_soc/src/tsadc_pwm_wdt.rs)

| Symbol | Value |
|---|---|
| TSADC_BASE | 0xff260000 |
| TSADC_USER_CON | 0x0 |
| TSADC_AUTO_CON | 0x4 |
| TSADC_INT_EN | 0x8 |
| TSADC_INT_PD | 0xc |
| TSADC_DATA0 | 0x20 |
| TSADC_COMP0_INT | 0x30 |
| TSADC_COMP0_SHUT | 0x40 |
| TSADC_HIGHT_INT_DEBOUNCE | 0x60 |
| TSADC_HIGHT_TSHUT_DEBOUNCE | 0x64 |
| TSADC_AUTO_PERIOD | 0x68 |
| TSADC_AUTO_PERIOD_HT | 0x6c |
| AUTO_EN | 0x1 |
| AUTO_Q_SEL | 0x2 |
| AUTO_TSHUT_POLARITY_HIGH | 0x100 |
| TSADC_DATA_MASK | 0x3ff |
| TSADC_CLK_HZ | 0xb71b0 |
| CHAN_CPU | 0x0 |
| CHAN_GPU | 0x1 |
| SHUTDOWN_MC | 0x1d4c0 |
| PWM_BASE | 0xff420000 |
| PWM_CNT | 0x0 |
| PWM_PERIOD | 0x4 |
| PWM_DUTY | 0x8 |
| PWM_CTRL | 0xc |
| PWM_CHANNEL_STRIDE | 0x10 |
| PWM_ENABLE | 0x1 |
| PWM_CONTINUOUS | 0x2 |
| PWM_DUTY_POSITIVE | 0x8 |
| PWM_INACTIVE_POSITIVE | 0x10 |
| BACKLIGHT_PERIOD_NS | 0x61a8 |
| WDT_BASE | 0xff848000 |
| WDT_CR | 0x0 |
| WDT_TORR | 0x4 |
| WDT_CCVR | 0x8 |
| WDT_CRR | 0xc |
| WDT_STAT | 0x10 |
| WDT_EOI | 0x14 |
| WDT_EN | 0x1 |
| WDT_KICK | 0x76 |

### DW-MMC and card sectors

[Register definitions](../../../platforms/rk3399/drivers/rk3399_soc/src/dwmmc.rs)

| Symbol | Value |
|---|---|
| SDMMC_BASE | 0xfe320000 |
| SECTOR | 0x200 |
| CTRL | 0x0 |
| PWREN | 0x4 |
| CLKDIV | 0x8 |
| CLKSRC | 0xc |
| CLKENA | 0x10 |
| TMOUT | 0x14 |
| CTYPE | 0x18 |
| BLKSIZ | 0x1c |
| BYTCNT | 0x20 |
| INTMASK | 0x24 |
| CMDARG | 0x28 |
| CMD | 0x2c |
| RESP0 | 0x30 |
| RESP1 | 0x34 |
| RESP2 | 0x38 |
| RESP3 | 0x3c |
| MINTSTS | 0x40 |
| RINTSTS | 0x44 |
| STATUS | 0x48 |
| FIFOTH | 0x4c |
| CDETECT | 0x50 |
| WRTPRT | 0x54 |
| TCBCNT | 0x5c |
| TBBCNT | 0x60 |
| VERID | 0x6c |
| HCON | 0x70 |
| UHS_REG | 0x74 |
| RST_N | 0x78 |
| BMOD | 0x80 |
| DBADDR | 0x88 |
| IDSTS | 0x8c |
| IDINTEN | 0x90 |
| DATA | 0x200 |
| CTRL_RESET | 0x1 |
| CTRL_FIFO_RESET | 0x2 |
| CTRL_DMA_RESET | 0x4 |
| CTRL_ALL_RESETS | 0x7 |
| CTRL_USE_IDMAC | 0x2000000 |
| CMD_START | 0x80000000 |
| CMD_USE_HOLD_REG | 0x20000000 |
| CMD_UPDATE_CLOCK_ONLY | 0x200000 |
| CMD_SEND_INIT | 0x8000 |
| CMD_STOP_ABORT | 0x4000 |
| CMD_WAIT_PRVDATA | 0x2000 |
| CMD_SEND_AUTO_STOP | 0x1000 |
| CMD_WRITE | 0x400 |
| CMD_DATA_EXPECTED | 0x200 |
| CMD_CHECK_CRC | 0x100 |
| CMD_LONG_RESP | 0x80 |
| CMD_RESP_EXPECTED | 0x40 |
| INT_RE | 0x2 |
| INT_CMD_DONE | 0x4 |
| INT_DTO | 0x8 |
| INT_TXDR | 0x10 |
| INT_RXDR | 0x20 |
| INT_RCRC | 0x40 |
| INT_DCRC | 0x80 |
| INT_RTO | 0x100 |
| INT_DRTO | 0x200 |
| INT_HTO | 0x400 |
| INT_FRUN | 0x800 |
| INT_HLE | 0x1000 |
| INT_SBE | 0x2000 |
| INT_ACD | 0x4000 |
| INT_EBE | 0x8000 |
| INT_DATA_ERRORS | 0xae80 |
| STATUS_FIFO_EMPTY | 0x4 |
| STATUS_DATA_BUSY | 0x200 |
| FIFO_WORDS | 0x100 |
| CMD_TIMEOUT_US | 0x186a0 |
| DATA_TIMEOUT_US | 0xf4240 |
| INIT_TIMEOUT_US | 0xf4240 |
| IDMAC_OWN | 0x80000000 |
| IDMAC_CH | 0x10 |
| IDMAC_FS | 0x8 |
| IDMAC_LD | 0x4 |
| IDMAC_DIC | 0x2 |
| IDMAC_MAX_BYTES | 0x1000 |
| PARM_LBA | 0x2000 |
| MISC_LBA | 0x8000 |
| MISC_SECTORS | 0x2000 |
| BOOT_LBA | 0x1e000 |
| BOOT_SECTORS | 0x10000 |
| RECOVERY_LBA | 0x2e000 |
| RECOVERY_SECTORS | 0x20000 |
| OOSDATA_LBA | 0x7e000 |
| RIGOL_LBA | 0x4d0440 |

### PCIe root complex and endpoint configuration

[Register definitions](../../../platforms/rk3399/drivers/rk3399_pcie_xdma/src/pcie_rc.rs)

| Symbol | Value |
|---|---|
| APB_BASE | 0xfd000000 |
| AXI_BASE | 0xf8000000 |
| AXI_CFG_LEN | 0x2000000 |
| MEM_BASE | 0xfa000000 |
| MEM_LEN | 0x1e00000 |
| GRF_BASE | 0xff770000 |
| XDMA_VENDOR | 0x10ee |
| XDMA_DEVICE | 0x7022 |
| CONFIG | 0x0 |
| DEBUG_OUT_0 | 0x3c |
| BASIC_STATUS1 | 0x48 |
| INT_MASK | 0x4c |
| INT_STATUS | 0x50 |
| CONF_ENABLE | 0x1 |
| LINK_TRAIN_ENABLE | 0x2 |
| ARI_ENABLE | 0x8 |
| LANE_NUM_MASK | 0x30 |
| MODE_SELECT_RC | 0x40 |
| GEN_SEL_2 | 0x80 |
| LINK_STATUS_MASK | 0x300000 |
| LINK_STATUS_UP | 0x300000 |
| LTSSM_MASK | 0x3f |
| LTSSM_L0 | 0x10 |
| CTRL | 0x900000 |
| CTRL_PLC1 | 0x900004 |
| CONFIG_VENDOR | 0x900044 |
| INT_MASK | 0x900210 |
| RC_BAR_CONF | 0x900300 |
| PL_CONF_SPEED_MASK | 0x18 |
| PL_CONF_SPEED_5G | 0x8 |
| PL_CONF_LANE_MASK | 0x6 |
| PL_CONF_LANE_SHIFT | 0x1 |
| PLC1_FTS_MASK | 0xffff00 |
| PLC1_FTS_SHIFT | 0x8 |
| PLC1_FTS_CNT | 0xffff |
| ROCKCHIP_VENDOR_ID | 0x1d87 |
| BASE | 0x800000 |
| RID_CCR | 0x800008 |
| LINK_CAP | 0x8000cc |
| LCS | 0x8000d0 |
| LINK_CAP_L0S | 0x400 |
| LCS_RETRAIN | 0x20 |
| CLASS_BRIDGE | 0x6040000 |
| OB_BASE | 0xc00000 |
| OB_STRIDE | 0x20 |
| OB_ADDR0 | 0x0 |
| OB_ADDR1 | 0x4 |
| OB_DESC0 | 0x8 |
| OB_DESC1 | 0xc |
| IB_BASE | 0xc00800 |
| IB_STRIDE | 0x8 |
| ADDR0_NUM_BITS | 0x3f |
| ADDR0_LO_ADDR | 0xffffff00 |
| DESC0_TYPE_MASK | 0xf |
| DESC0_FIXED | 0x800000 |
| TYPE_MEM | 0x2 |
| TYPE0_CFG | 0xa |
| TYPE1_CFG | 0xb |
| REGION0_PASS_BITS | 0x18 |
| MEM_REGION_PASS_BITS | 0x13 |
| MEM_REGION_SIZE | 0x100000 |
| IB_RAM_REGION | 0x2 |
| IB_RAM_PASS_BITS | 0x1f |
| PCIE_LANEOFF | 0xe214 |
| PCIE_CONF | 0xe220 |
| PCIE_STATUS | 0xe2a4 |
| PLL_LOCKED | 0x200 |
| PLL_OUTPUT | 0x400 |
| CFG_DATA_SHIFT | 0x7 |
| CFG_DATA_MASK | 0xf |
| CFG_ADDR_SHIFT | 0x1 |
| CFG_ADDR_MASK | 0x3f |
| CFG_WR_ENABLE | 0x1 |
| CFG_PLL_LOCK | 0x10 |
| CFG_CLK_TEST | 0x10 |
| CFG_CLK_SCC | 0x12 |
| CFG_SEPE_RATE | 0x8 |
| CFG_PLL_100M | 0x8 |
| LANE_IDLE_A_SHIFT | 0x3 |
| LANES | 0x4 |
| VENDOR_DEVICE | 0x0 |
| COMMAND | 0x4 |
| BAR0 | 0x10 |
| BRIDGE_BUSES | 0x18 |
| BRIDGE_MEM | 0x20 |
| CMD_MEM | 0x2 |
| CMD_MASTER | 0x4 |
| LINK_LANES_DEFAULT | 0x4 |

### XDMA channels, descriptors and write-back

[Register definitions](../../../platforms/rk3399/drivers/rk3399_pcie_xdma/src/xdma.rs)

| Symbol | Value |
|---|---|
| BAR0_LEN | 0x10000 |
| BAR1_LEN | 0x8000 |
| MAX_DESC_BYTES | 0x400000 |
| DESC_LEN | 0x20 |
| WB_LEN | 0x20 |
| H2C_CHANNEL | 0x0 |
| C2H_CHANNEL | 0x1000 |
| IRQ | 0x2000 |
| CONFIG | 0x3000 |
| H2C_SGDMA | 0x4000 |
| C2H_SGDMA | 0x5000 |
| SGDMA_COMMON | 0x6000 |
| CH_STRIDE | 0x100 |
| CH_IDENTIFIER | 0x0 |
| CH_CONTROL | 0x4 |
| CH_CONTROL_W1S | 0x8 |
| CH_CONTROL_W1C | 0xc |
| CH_STATUS | 0x40 |
| CH_STATUS_RC | 0x44 |
| CH_COMPLETED_COUNT | 0x48 |
| CH_ALIGNMENTS | 0x4c |
| CH_POLL_WB_LO | 0x88 |
| CH_POLL_WB_HI | 0x8c |
| CH_INT_MASK | 0x90 |
| SG_DESC_LO | 0x80 |
| SG_DESC_HI | 0x84 |
| SG_DESC_ADJACENT | 0x88 |
| IRQ_CHANNEL_EN | 0x10 |
| IRQ_CHANNEL_EN_W1S | 0x14 |
| IRQ_CHANNEL_EN_W1C | 0x18 |
| IRQ_CHANNEL_PENDING | 0x4c |
| CTRL_RUN | 0x1 |
| IE_DESC_STOPPED | 0x2 |
| IE_DESC_COMPLETED | 0x4 |
| IE_ALIGN_MISMATCH | 0x8 |
| IE_MAGIC_STOPPED | 0x10 |
| IE_INVALID_LENGTH | 0x20 |
| IE_IDLE_STOPPED | 0x40 |
| IE_READ_ERROR | 0x3e00 |
| IE_DESC_ERROR | 0xf80000 |
| CTRL_NON_INCR_ADDR | 0x2000000 |
| CTRL_POLL_MODE_WB | 0x4000000 |
| STAT_BUSY | 0x1 |
| STAT_ERRORS | 0xf83e38 |
| ID_SUBSYSTEM | 0x1fc |
| TARGET_H2C | 0x0 |
| TARGET_C2H | 0x1 |
| TARGET_IRQ | 0x2 |
| TARGET_CONFIG | 0x3 |
| MAGIC | 0xad4b0000 |
| MAGIC_MASK | 0xffff0000 |
| STOP | 0x1 |
| COMPLETED | 0x2 |
| EOP | 0x10 |
| MAX_BYTES | 0xfffffff |
| MAGIC | 0x52b40000 |
| MAGIC_MASK | 0xffff0000 |
| EOP | 0x1 |

### Video output processor

[Register definitions](../../../platforms/rk3399/drivers/rk3399_display/src/vop.rs)

| Symbol | Value |
|---|---|
| VOPL_BASE | 0xff8f0000 |
| VOPB_BASE | 0xff900000 |
| REG_CFG_DONE | 0x0 |
| VERSION_INFO | 0x4 |
| SYS_CTRL | 0x8 |
| DSP_CTRL0 | 0x10 |
| DSP_CTRL1 | 0x14 |
| DSP_BG | 0x18 |
| WIN0_CTRL0 | 0x30 |
| WIN0_VIR | 0x3c |
| WIN0_YRGB_MST | 0x40 |
| WIN0_ACT_INFO | 0x48 |
| WIN0_DSP_INFO | 0x4c |
| WIN0_DSP_ST | 0x50 |
| DSP_HTOTAL_HS_END | 0x188 |
| DSP_HACT_ST_END | 0x18c |
| DSP_VTOTAL_VS_END | 0x190 |
| DSP_VACT_ST_END | 0x194 |
| INTR_EN0 | 0x280 |
| INTR_CLEAR0 | 0x284 |
| INTR_STATUS0 | 0x288 |
| INTR_RAW_STATUS0 | 0x28c |
| LINE_FLAG | 0x290 |
| DP_OUT_EN | 0x800 |
| HDMI_OUT_EN | 0x2000 |
| EDP_OUT_EN | 0x4000 |
| MIPI_OUT_EN | 0x8000 |
| STANDBY | 0x400000 |
| WIN_EN | 0x1 |
| WIN_FMT_ARGB8888 | 0x0 |
| INTR_FS | 0x1 |
| INTR_LINE_FLAG | 0x8 |
| INTR_BUS_ERROR | 0x20 |
| OUT_MODE_P888 | 0x0 |
| OUT_MODE_RGB_AAA | 0xf |
| POL_HSYNC_POS | 0x1 |
| POL_VSYNC_POS | 0x2 |

### MIPI DSI, D-PHY and DCS

[Register definitions](../../../platforms/rk3399/drivers/rk3399_display/src/mipi_dsi.rs)

| Symbol | Value |
|---|---|
| DSI_BASE | 0xff960000 |
| GRF_BASE | 0xff770000 |
| VERSION | 0x0 |
| PWR_UP | 0x4 |
| CLKMGR_CFG | 0x8 |
| DPI_VCID | 0xc |
| DPI_COLOR_CODING | 0x10 |
| DPI_CFG_POL | 0x14 |
| DPI_LP_CMD_TIM | 0x18 |
| PCKHDL_CFG | 0x2c |
| GEN_VCID | 0x30 |
| MODE_CFG | 0x34 |
| VID_MODE_CFG | 0x38 |
| VID_PKT_SIZE | 0x3c |
| VID_NUM_CHUNKS | 0x40 |
| VID_NULL_SIZE | 0x44 |
| VID_HSA_TIME | 0x48 |
| VID_HBP_TIME | 0x4c |
| VID_HLINE_TIME | 0x50 |
| VID_VSA_LINES | 0x54 |
| VID_VBP_LINES | 0x58 |
| VID_VFP_LINES | 0x5c |
| VID_VACTIVE_LINES | 0x60 |
| CMD_MODE_CFG | 0x68 |
| GEN_HDR | 0x6c |
| GEN_PLD_DATA | 0x70 |
| CMD_PKT_STATUS | 0x74 |
| TO_CNT_CFG | 0x78 |
| BTA_TO_CNT | 0x8c |
| LPCLK_CTRL | 0x94 |
| PHY_TMR_LPCLK_CFG | 0x98 |
| PHY_TMR_CFG | 0x9c |
| PHY_RSTZ | 0xa0 |
| PHY_IF_CFG | 0xa4 |
| PHY_STATUS | 0xb0 |
| PHY_TST_CTRL0 | 0xb4 |
| PHY_TST_CTRL1 | 0xb8 |
| INT_ST0 | 0xbc |
| INT_ST1 | 0xc0 |
| INT_MSK0 | 0xc4 |
| INT_MSK1 | 0xc8 |
| GRF_SOC_CON20 | 0x6250 |
| GRF_SOC_CON22 | 0x6258 |
| GEN_CMD_EMPTY | 0x1 |
| GEN_CMD_FULL | 0x2 |
| GEN_PLD_W_EMPTY | 0x4 |
| GEN_PLD_W_FULL | 0x8 |
| PHY_LOCK | 0x1 |
| PHY_STOPSTATE_CLK | 0x4 |
| PHY_SHUTDOWNZ | 0x1 |
| PHY_RSTZ | 0x2 |
| PHY_ENABLECLK | 0x4 |
| PHY_TESTCLR | 0x1 |
| PHY_TESTCLK | 0x2 |
| PHY_TESTEN | 0x10000 |
| TXREQUESTCLKHS | 0x1 |
| BTA_EN | 0x4 |
| EOTP_TX_EN | 0x1 |
| VID_MODE_BURST | 0x2 |
| VID_LP_ALL | 0x3f00 |
| VID_LP_CMD_EN | 0x8000 |
| CMD_MODE_ALL_LP | 0x10f7f00 |
| COLOR_CODING_24BIT | 0x5 |
| POL_HSYNC_LOW | 0x4 |
| POL_VSYNC_LOW | 0x2 |
| DCS_SHORT_WRITE_0 | 0x5 |
| DCS_SHORT_WRITE_1 | 0x15 |
| DCS_LONG_WRITE | 0x39 |
| GENERIC_LONG_WRITE | 0x29 |
| EXIT_SLEEP_MODE | 0x11 |
| ENTER_SLEEP_MODE | 0x10 |
| SET_DISPLAY_ON | 0x29 |
| SET_DISPLAY_OFF | 0x28 |
| SET_TEAR_OFF | 0x34 |
| PHY_REF_HZ | 0x16e3600 |
| PLL_INPUT_DIV | 0x17 |
| PLL_LOOP_DIV | 0x18 |
| PLL_DIV_CTRL | 0x19 |
| HS_FREQ_RANGE | 0x44 |
| LANES | 0x4 |
| BPP | 0x18 |
| MS | 0xf4240 |

### HDMI registers and PHY

[Register definitions](../../../platforms/rk3399/drivers/rk3399_display/src/hdmi.rs)

| Symbol | Value |
|---|---|
| HDMI_BASE | 0xff940000 |
| DESIGN_ID | 0x0 |
| REVISION_ID | 0x1 |
| PRODUCT_ID0 | 0x2 |
| PRODUCT_ID1 | 0x3 |
| CONFIG2_ID | 0x6 |
| IH_PHY_STAT0 | 0x104 |
| IH_I2CM_STAT0 | 0x105 |
| IH_I2CMPHY_STAT0 | 0x108 |
| IH_MUTE_FIRST | 0x180 |
| IH_MUTE_LAST | 0x188 |
| IH_MUTE_PHY_STAT0 | 0x184 |
| IH_MUTE | 0x1ff |
| TX_INVID0 | 0x200 |
| TX_INSTUFFING | 0x201 |
| VP_PR_CD | 0x801 |
| VP_STUFF | 0x802 |
| VP_REMAP | 0x803 |
| VP_CONF | 0x804 |
| FC_INVIDCONF | 0x1000 |
| FC_INHACTV0 | 0x1001 |
| FC_INHACTV1 | 0x1002 |
| FC_INHBLANK0 | 0x1003 |
| FC_INHBLANK1 | 0x1004 |
| FC_INVACTV0 | 0x1005 |
| FC_INVACTV1 | 0x1006 |
| FC_INVBLANK | 0x1007 |
| FC_HSYNCINDELAY0 | 0x1008 |
| FC_HSYNCINDELAY1 | 0x1009 |
| FC_HSYNCINWIDTH0 | 0x100a |
| FC_HSYNCINWIDTH1 | 0x100b |
| FC_VSYNCINDELAY | 0x100c |
| FC_VSYNCINWIDTH | 0x100d |
| FC_CTRLDUR | 0x1011 |
| FC_EXCTRLDUR | 0x1012 |
| FC_EXCTRLSPAC | 0x1013 |
| FC_CH0PREAM | 0x1014 |
| FC_CH1PREAM | 0x1015 |
| FC_CH2PREAM | 0x1016 |
| PHY_CONF0 | 0x3000 |
| PHY_TST0 | 0x3001 |
| PHY_STAT0 | 0x3004 |
| PHY_MASK0 | 0x3006 |
| PHY_POL0 | 0x3007 |
| PHY_I2CM_SLAVE | 0x3020 |
| PHY_I2CM_ADDRESS | 0x3021 |
| PHY_I2CM_DATAO_1 | 0x3022 |
| PHY_I2CM_DATAO_0 | 0x3023 |
| PHY_I2CM_DATAI_1 | 0x3024 |
| PHY_I2CM_DATAI_0 | 0x3025 |
| PHY_I2CM_OPERATION | 0x3026 |
| MC_CLKDIS | 0x4001 |
| MC_SWRSTZ | 0x4002 |
| MC_FLOWCTRL | 0x4004 |
| MC_PHYRSTZ | 0x4005 |
| MC_LOCKONCLOCK | 0x4006 |
| MC_HEACPHY_RST | 0x4007 |
| I2CM_SLAVE | 0x7e00 |
| I2CM_ADDRESS | 0x7e01 |
| I2CM_DATAI | 0x7e03 |
| I2CM_OPERATION | 0x7e04 |
| I2CM_DIV | 0x7e07 |
| I2CM_SEGADDR | 0x7e08 |
| I2CM_SOFTRSTZ | 0x7e09 |
| I2CM_SEGPTR | 0x7e0a |
| PHY_HPD | 0x2 |
| PHY_TX_LOCK | 0x1 |
| IH_PHY_HPD | 0x1 |
| I2CM_ERROR | 0x1 |
| I2CM_DONE | 0x2 |
| I2CM_OP_READ | 0x1 |
| I2CM_OP_READ_EXT | 0x2 |
| PHY_I2CM_OP_READ | 0x1 |
| PHY_I2CM_OP_WRITE | 0x10 |
| CONF0_TXPWRON | 0x8 |
| CONF0_ENHPDRXSENSE | 0x4 |
| CONF0_PDDQ | 0x10 |
| CONF0_SVSRET | 0x20 |
| CONF0_SELDATAENPOL | 0x2 |
| CONF0_IDLE | 0x6 |
| PHY_RESET | 0x1 |
| CLKDIS_VIDEO_ONLY | 0x78 |
| CLOCK_PIXEL | 0x40 |
| CLOCK_TMDS | 0x20 |
| DDC_ADDR | 0x50 |
| DDC_SEGMENT_ADDR | 0x30 |
| PHY_I2C_ADDR | 0x69 |
| MS | 0xf4240 |
| CKCALCTRL | 0x5 |
| CPCE_CTRL | 0x6 |
| CKSYMTXCTRL | 0x9 |
| VLEVCTRL | 0xe |
| CURRCTRL | 0x10 |
| PLLPHBYCTRL | 0x13 |
| GMPCTRL | 0x15 |
| TXTERM | 0x19 |
| EDID_HEADER | 0x0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x0 |

### Mali-T860 GPU

[Register definitions](../../../platforms/rk3399/mali/src/regs.rs)

| Symbol | Value |
|---|---|
| GPU_BASE | 0xff9a0000 |
| GPU_ID | 0x0 |
| L2_FEATURES | 0x4 |
| TILER_FEATURES | 0xc |
| MEM_FEATURES | 0x10 |
| MMU_FEATURES | 0x14 |
| AS_PRESENT | 0x18 |
| JS_PRESENT | 0x1c |
| GPU_IRQ_RAWSTAT | 0x20 |
| GPU_IRQ_CLEAR | 0x24 |
| GPU_IRQ_MASK | 0x28 |
| GPU_IRQ_STATUS | 0x2c |
| GPU_COMMAND | 0x30 |
| GPU_STATUS | 0x34 |
| GPU_FAULTSTATUS | 0x3c |
| SHADER_PRESENT_LO | 0x100 |
| TILER_PRESENT_LO | 0x110 |
| L2_PRESENT_LO | 0x120 |
| SHADER_READY_LO | 0x140 |
| TILER_READY_LO | 0x150 |
| L2_READY_LO | 0x160 |
| SHADER_PWRON_LO | 0x180 |
| TILER_PWRON_LO | 0x190 |
| L2_PWRON_LO | 0x1a0 |
| SHADER_PWROFF_LO | 0x1c0 |
| TILER_PWROFF_LO | 0x1d0 |
| L2_PWROFF_LO | 0x1e0 |
| JOB_IRQ_CLEAR | 0x1004 |
| JOB_IRQ_MASK | 0x1008 |
| MMU_IRQ_CLEAR | 0x2004 |
| MMU_IRQ_MASK | 0x2008 |
| IRQ_GPU_FAULT | 0x1 |
| IRQ_MULTIPLE_FAULT | 0x80 |
| IRQ_RESET_COMPLETED | 0x100 |
| IRQ_POWER_CHANGED_SINGLE | 0x200 |
| IRQ_POWER_CHANGED_ALL | 0x400 |
| IRQ_CLEAN_CACHES_COMPLETED | 0x20000 |
| CMD_SOFT_RESET | 0x1 |
| CMD_HARD_RESET | 0x2 |
| CMD_CLEAN_INV_CACHES | 0x8 |
| IRQ_DEFAULT | 0x20581 |
| PRODUCT_T860 | 0x860 |
| MS | 0xf4240 |

### DesignWare MAC and Clause 22 PHY

[Register definitions](../../../platforms/rk3399/drivers/rk3399_net_usb/src/gmac.rs)

| Symbol | Value |
|---|---|
| GMAC_BASE | 0xfe300000 |
| PHY_ADDR | 0x0 |
| PHY_RESET_HOLD_NS | 0x989680 |
| PHY_RESET_WAIT_NS | 0x2faf080 |
| TX_DELAY | 0x1e |
| RX_DELAY | 0x16 |
| MAC_CONFIG | 0x0 |
| MAC_FRAME_FILTER | 0x4 |
| MII_ADDR | 0x10 |
| MII_DATA | 0x14 |
| FLOW_CTRL | 0x18 |
| VERSION | 0x20 |
| INT_STATUS | 0x38 |
| INT_MASK | 0x3c |
| ADDR0_HIGH | 0x40 |
| ADDR0_LOW | 0x44 |
| DMA_BUS_MODE | 0x1000 |
| DMA_TX_POLL | 0x1004 |
| DMA_RX_POLL | 0x1008 |
| DMA_RX_BASE | 0x100c |
| DMA_TX_BASE | 0x1010 |
| DMA_STATUS | 0x1014 |
| DMA_OP_MODE | 0x1018 |
| DMA_INTR_EN | 0x101c |
| DMA_CUR_TX_DESC | 0x1048 |
| DMA_CUR_RX_DESC | 0x104c |
| GRF_SOC_CON5 | 0xc214 |
| GRF_SOC_CON6 | 0xc218 |
| CFG_RE | 0x4 |
| CFG_TE | 0x8 |
| CFG_ACS | 0x80 |
| CFG_DM | 0x800 |
| CFG_FES | 0x4000 |
| CFG_PS | 0x8000 |
| FILTER_PR | 0x1 |
| FILTER_PM (pass all multicast) | 0x10 |
| MII_BUSY | 0x1 |
| MII_WRITE | 0x2 |
| ADDR_AE | 0x80000000 |
| BUS_SWR | 0x1 |
| BUS_PBL_8 | 0x800 |
| BUS_FB | 0x10000 |
| BUS_AAL | 0x2000000 |
| OP_SR | 0x2 |
| OP_ST | 0x2000 |
| OP_TSF | 0x200000 |
| OP_RSF | 0x2000000 |
| ST_TI | 0x1 |
| ST_TU | 0x4 |
| ST_RI | 0x40 |
| ST_RU | 0x80 |
| ST_AIS | 0x8000 |
| ST_NIS | 0x10000 |
| INTR_DEFAULT | 0x180c1 |
| OWN | 0x80000000 |
| TX_IC | 0x40000000 |
| TX_LS | 0x20000000 |
| TX_FS | 0x10000000 |
| TX_TER | 0x200000 |
| TX_ES | 0x8000 |
| RX_ES | 0x8000 |
| RX_FS | 0x200 |
| RX_LS | 0x100 |
| RX_FL_SHIFT | 0x10 |
| RX_FL_MASK | 0x3fff |
| RX_RER | 0x8000 |
| LEN | 0x10 |
| BMCR | 0x0 |
| BMSR | 0x1 |
| PHYID1 | 0x2 |
| PHYID2 | 0x3 |
| ANAR | 0x4 |
| ANLPAR | 0x5 |
| BMCR_RESET | 0x8000 |
| BMCR_ANENABLE | 0x1000 |
| BMCR_ANRESTART | 0x200 |
| BMSR_LINK | 0x4 |
| BMSR_ANEGCOMPLETE | 0x20 |
| ADV_10HALF | 0x20 |
| ADV_10FULL | 0x40 |
| ADV_100HALF | 0x80 |
| ADV_100FULL | 0x100 |
| ADV_CSMA | 0x1 |
| ADV_ALL | 0x1e1 |
| BUF_LEN | 0x600 |
| MAX_FRAME | 0x5ee |
| FCS_LEN | 0x4 |

### DWC3 and host PHY

[Register definitions](../../../platforms/rk3399/drivers/rk3399_net_usb/src/dwc3_xhci.rs)

| Symbol | Value |
|---|---|
| USB3_OTG_BASE | 0xfe800000 |
| USB3_HOST_BASE | 0xfe900000 |
| GSBUSCFG0 | 0xc100 |
| GCTL | 0xc110 |
| GSTS | 0xc118 |
| GUCTL1 | 0xc11c |
| GSNPSID | 0xc120 |
| GUSB2PHYCFG | 0xc200 |
| GUSB3PIPECTL | 0xc2c0 |
| GCTL_DSBLCLKGTNG | 0x1 |
| GCTL_CORESOFTRESET | 0x800 |
| GCTL_PRTCAPDIR_MASK | 0x3000 |
| GCTL_PRTCAP_HOST | 0x1000 |
| GCTL_PRTCAP_DEVICE | 0x2000 |
| GCTL_PRTCAP_OTG | 0x3000 |
| GUSB2_PHYIF_16 | 0x8 |
| GUSB2_SUSPHY | 0x40 |
| GUSB2_ENBLSLPM | 0x100 |
| GUSB2_USBTRDTIM_MASK | 0x3c00 |
| GUSB2_USBTRDTIM_16 | 0x1400 |
| GUSB2_U2_FREECLK_EXISTS | 0x40000000 |
| GUSB2_PHYSOFTRST | 0x80000000 |
| GUSB3_SUSPHY | 0x20000 |
| GUSB3_DELAYP1P2P3 | 0x40000 |
| GUSB3_PHYSOFTRST | 0x80000000 |
| GUCTL1_PARKMODE_DISABLE_HS | 0x10000 |
| GUCTL1_PARKMODE_DISABLE_SS | 0x20000 |
| GUCTL1_TX_IPGAP_LINECHECK_DIS | 0x10000000 |
| SNPSID_USB3 | 0x5533 |
| CAPLENGTH | 0x0 |
| HCSPARAMS1 | 0x4 |
| USBCMD | 0x0 |
| USBSTS | 0x4 |
| PORTSC | 0x400 |
| PORT_STRIDE | 0x10 |
| MS | 0xf4240 |

### Panel setup and temperature conversion

The table gives successive JD9365 register/value writes in hex, beginning at the listed step. Register 0xe0 selects the page. Send each pair as a DCS short write.

| First step | Register / data in bus order |
|---|---|
| 1 | 0xe0/0x0, 0xe1/0x93, 0xe2/0x65, 0xe3/0xf8, 0x80/0x3, 0xe0/0x1, 0x0/0x0, 0x1/0x25 |
| 9 | 0x3/0x0, 0x4/0x30, 0xc/0x74, 0x17/0x0, 0x18/0xc7, 0x19/0x1, 0x1a/0x0, 0x1b/0xc7 |
| 17 | 0x1c/0x1, 0x24/0xfe, 0x37/0x19, 0x35/0x28, 0x38/0x5, 0x39/0x8, 0x3a/0x12, 0x3c/0x7e |
| 25 | 0x3d/0xff, 0x3e/0xff, 0x3f/0x7f, 0x40/0x6, 0x41/0xa0, 0x43/0x1e, 0x44/0xb, 0x55/0x2 |
| 33 | 0x57/0x6a, 0x59/0xa, 0x5a/0x2e, 0x5b/0x1a, 0x5c/0x15, 0x5d/0x7f, 0x5e/0x61, 0x5f/0x50 |
| 41 | 0x60/0x43, 0x61/0x3f, 0x62/0x32, 0x63/0x35, 0x64/0x1f, 0x65/0x38, 0x66/0x36, 0x67/0x36 |
| 49 | 0x68/0x54, 0x69/0x42, 0x6a/0x48, 0x6b/0x39, 0x6c/0x34, 0x6d/0x26, 0x6e/0x14, 0x6f/0x2 |
| 57 | 0x70/0x7f, 0x71/0x61, 0x72/0x50, 0x73/0x43, 0x74/0x3f, 0x75/0x32, 0x76/0x35, 0x77/0x1f |
| 65 | 0x78/0x38, 0x79/0x36, 0x7a/0x36, 0x7b/0x54, 0x7c/0x42, 0x7d/0x48, 0x7e/0x39, 0x7f/0x34 |
| 73 | 0x80/0x26, 0x81/0x14, 0x82/0x2, 0xe0/0x2, 0x0/0x52, 0x1/0x5f, 0x2/0x5f, 0x3/0x50 |
| 81 | 0x4/0x77, 0x5/0x57, 0x6/0x5f, 0x7/0x4e, 0x8/0x4c, 0x9/0x5f, 0xa/0x4a, 0xb/0x48 |
| 89 | 0xc/0x5f, 0xd/0x46, 0xe/0x44, 0xf/0x40, 0x10/0x5f, 0x11/0x5f, 0x12/0x5f, 0x13/0x5f |
| 97 | 0x14/0x5f, 0x15/0x5f, 0x16/0x53, 0x17/0x5f, 0x18/0x5f, 0x19/0x51, 0x1a/0x77, 0x1b/0x57 |
| 105 | 0x1c/0x5f, 0x1d/0x4f, 0x1e/0x4d, 0x1f/0x5f, 0x20/0x4b, 0x21/0x49, 0x22/0x5f, 0x23/0x47 |
| 113 | 0x24/0x45, 0x25/0x41, 0x26/0x5f, 0x27/0x5f, 0x28/0x5f, 0x29/0x5f, 0x2a/0x5f, 0x2b/0x5f |
| 121 | 0x2c/0x13, 0x2d/0x1f, 0x2e/0x1f, 0x2f/0x1, 0x30/0x17, 0x31/0x17, 0x32/0x1f, 0x33/0xd |
| 129 | 0x34/0xf, 0x35/0x1f, 0x36/0x5, 0x37/0x7, 0x38/0x1f, 0x39/0x9, 0x3a/0xb, 0x3b/0x11 |
| 137 | 0x3c/0x1f, 0x3d/0x1f, 0x3e/0x1f, 0x3f/0x1f, 0x40/0x1f, 0x41/0x1f, 0x42/0x12, 0x43/0x1f |
| 145 | 0x44/0x1f, 0x45/0x0, 0x46/0x17, 0x47/0x17, 0x48/0x1f, 0x49/0xc, 0x4a/0xe, 0x4b/0x1f |
| 153 | 0x4c/0x4, 0x4d/0x6, 0x4e/0x1f, 0x4f/0x8, 0x50/0xa, 0x51/0x10, 0x52/0x1f, 0x53/0x1f |
| 161 | 0x54/0x1f, 0x55/0x1f, 0x56/0x1f, 0x57/0x1f, 0x58/0x40, 0x5b/0x10, 0x5c/0x6, 0x5d/0x40 |
| 169 | 0x5e/0x0, 0x5f/0x0, 0x60/0x40, 0x61/0x3, 0x62/0x4, 0x63/0x6c, 0x64/0x6c, 0x65/0x75 |
| 177 | 0x66/0x8, 0x67/0xb4, 0x68/0x8, 0x69/0x6c, 0x6a/0x6c, 0x6b/0xc, 0x6d/0x0, 0x6e/0x0 |
| 185 | 0x6f/0x88, 0x75/0xbb, 0x76/0x0, 0x77/0x5, 0x78/0x2a, 0xe0/0x4, 0x0/0xe, 0x2/0xb3 |
| 193 | 0x9/0x61, 0xe/0x48, 0xe0/0x0, 0x35/0x0 |

The D-PHY threshold table selects the first upper lane-rate bound at or above the negotiated rate. All values below are hexadecimal, including the rate in Mbit/s.

| First entry | Upper rate / hsfreqrange |
|---|---|
| 1 | 0x5a/0x0, 0x64/0x10, 0x6e/0x20, 0x82/0x1, 0x8c/0x11, 0x96/0x21, 0xaa/0x2, 0xb4/0x12 |
| 9 | 0xc8/0x22, 0xdc/0x3, 0xf0/0x13, 0xfa/0x23, 0x10e/0x4, 0x12c/0x14, 0x14a/0x5, 0x168/0x15 |
| 17 | 0x190/0x25, 0x1c2/0x6, 0x1f4/0x16, 0x226/0x7, 0x258/0x17, 0x28a/0x8, 0x2bc/0x18, 0x2ee/0x9 |
| 25 | 0x320/0x19, 0x352/0x29, 0x384/0x39, 0x3b6/0xa, 0x3e8/0x1a, 0x41a/0x2a, 0x44c/0x3a, 0x47e/0xb |
| 33 | 0x4b0/0x1b, 0x4e2/0x2b, 0x514/0x3b, 0x546/0xc, 0x578/0x1c, 0x5aa/0x2c, 0x5dc/0x3c |

The TSADC conversion below pairs a decimal sensor code with degrees Celsius. Interpolate within this range.

| Code / °C | Code / °C |
|---|---|
| 402 / -40 | 410 / -35 |
| 419 / -30 | 427 / -25 |
| 436 / -20 | 444 / -15 |
| 453 / -10 | 461 / -5 |
| 470 / 0 | 478 / 5 |
| 487 / 10 | 496 / 15 |
| 504 / 20 | 513 / 25 |
| 521 / 30 | 530 / 35 |
| 538 / 40 | 547 / 45 |
| 555 / 50 | 564 / 55 |
| 573 / 60 | 581 / 65 |
| 590 / 70 | 599 / 75 |
| 607 / 80 | 616 / 85 |
| 624 / 90 | 633 / 95 |
| 642 / 100 | 650 / 105 |
| 659 / 110 | 668 / 115 |
| 677 / 120 | 685 / 125 |

### Hardware Entropy (ARM SMCCC TRNG & RK3399 Crypto v1 TRNG)

[COMMUNITY-RE] [PROVISIONAL] ARMv8.0 cores (Cortex-A53/A72 on RK3399) lack `FEAT_RNG` (`RNDR`). Kernel cryptographic entropy (`BOOT_FLAG_HW_CSPRNG`) may come from two hardware paths, tried in order after `FEAT_RNG`:

1. **ARM SMCCC TRNG Firmware Interface (ARM DEN0098, open standard):**
   - `TRNG_VERSION = 0x8400_0050` (32-bit fast call): returns version `>= 0x0001_0000` when implemented, or negative (`-1` / `NOT_SUPPORTED`).
   - `TRNG_FEATURES = 0x8400_0051` with `x1 = 0xC400_0053`: returns `>= 0` when 64-bit `TRNG_RND64` is implemented.
   - `TRNG_RND64 = 0xC400_0053` with `x1 = 64`: returns `x0 = 0` on success with 64 bits of hardware entropy in `x3` (retry on `x0 = -3` / `NO_ENTROPY`).

2. **RK3399 Crypto v1 TRNG MMIO (`CRYPTO0_BASE = 0xff8b0000`, `CRYPTO1_BASE = 0xff8b8000`, size `0x4000` each):**
   - Both blocks lie inside the 128 MiB Device-nGnRnE peripheral aperture (`0xf800_0000..0x1_0000_0000`).
   - Under TrustZone firmware (BL31/OP-TEE), SGRF may firewall `crypto0` to Secure World (reads return 0 / writes ignored); probe `crypto1` first and fall back to `crypto0` if needed.
   - CRU clocks (`0` = enabled, `1` = gated, hiword write-masked):
     - `crypto0`: `CRU_CLKGATE_CON7[7]` (`sclk_crypto0`), `CRU_CLKGATE_CON24[5]` (`hclk_m_crypto0`), `CRU_CLKGATE_CON24[6]` (`hclk_s_crypto0`); divider/mux in `CRU_CLKSEL_CON24` (`0x160`).
     - `crypto1`: `CRU_CLKGATE_CON7[8]` (`sclk_crypto1`), `CRU_CLKGATE_CON24[14]` (`hclk_m_crypto1`), `CRU_CLKGATE_CON24[15]` (`hclk_s_crypto1`); divider/mux in `CRU_CLKSEL_CON26` (`0x168`).
   - CRU soft resets (`1` = asserted, `0` = de-asserted, hiword write-masked):
     - `crypto0`: `CRU_SOFTRST_CON10[14]` (`srst_crypto0_s`), `CRU_SOFTRST_CON10[15]` (`srst_crypto0_m`), `CRU_SOFTRST_CON11[5]` (`srst_crypto0`).
     - `crypto1`: `CRU_SOFTRST_CON11[8]` (`srst_crypto1_s`), `CRU_SOFTRST_CON11[9]` (`srst_crypto1_m`), `CRU_SOFTRST_CON11[10]` (`srst_crypto1`).
   - Crypto v1 TRNG registers (relative to `CRYPTO0_BASE` or `CRYPTO1_BASE`):

| Symbol | Offset | Notes |
|---|---|---|
| CRYPTO_CTRL | 0x0008 | Hiword write-masked (`[31:16]` mask for `[15:0]`). Bit 8 = `TRNG_START` (auto-clears to 0 when 256-bit generation completes); bit 9 = `TRNG_FLUSH`. |
| CRYPTO_TRNG_CTRL | 0x0200 | Bit 16 = `OSC_ENABLE` (`1 << 16`); bits `[15:0]` = `SAMPLE_PERIOD` (non-zero oscillator cycles per bit, e.g. `200`..`1000`). |
| CRYPTO_TRNG_DOUT_0..7 | 0x0204..0x0220 | Eight consecutive 32-bit read-only output words (256 bits total, stride `0x4`). |

   - **Health-check contract before crediting hardware entropy:** Ungate clocks and pulse soft resets; program `CRYPTO_TRNG_CTRL = (1 << 16) | SAMPLE_PERIOD` and verify non-degenerate readback (`!= 0` and `!= 0xffff_ffff`); trigger two independent 256-bit cycles via `CRYPTO_CTRL = hiword(1 << 8, 1 << 8)` with bounded poll for bit 8 to clear; reject if any 256-bit block is all-zero, all-ones, all eight 32-bit words identical, or if the two consecutive 256-bit blocks are equal. Flush via `CRYPTO_CTRL = hiword(1 << 9, 1 << 9)` after reading.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Qualify clock and PHY delay settings on other board revisions. A named register in the register index is a reference for its owning block; confirm variant, width and any hiword semantics before writes. Validate display timings and measured watchdog period on the target board.

## Revision Log

- 2026-12-06 · r1 · Distilled host, thermal, DMA, storage and display contracts from the clean-room drivers.
- 2026-12-07 · r2 · Fixed the swapped VOPB/VOPL bases; added HDMI power domain PD_HDCP, its clock gates and VOPB resets, the DDC pin sharing with I2C3, and the TMDS PHY read-back.
- 2026-12-20 · r3 · Added Stage-A hardware entropy specification for ARM SMCCC TRNG (DEN0098) and RK3399 Crypto v1 TRNG (`crypto0`/`crypto1` bases, CRU clock gates/resets, TRNG registers, and health-check contract).
- 2026-12-24 · r4 · Added the GMAC frame filter's pass-all-multicast bit (FILTER_PM), which mDNS reception needs.
- 2026-12-24 · r5 · Replaced the unknown TMDS PHY settings with their derivation from the TRM and AN4671; added HPD detection, the mode-set order, VOPB's HDMI output mode and the HDMI resets.
- 2026-12-24 · r6 · Set SVSRET while the PHY is powered; corrected the MC_LOCKONCLOCK bits; added the first live HDMI readings and the PHY's power-up time.
- 2026-12-29 · r7 · Added the DWC3 settings the device tree asks for (GUSB2PHYCFG bit 30, GUSB3PIPECTL bit 18, GUCTL1), from the first device on the front port.
