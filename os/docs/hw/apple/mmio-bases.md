---
doc_id: apple.mmio-bases
platform: apple
last_verified: 2026-12-06
revision: 1
confidence: DT-VERIFIED
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# Apple Device Tree address maps

[DT-VERIFIED] Each cell lists unit addresses exactly as represented in the corresponding DTSI group, with multiple instances sorted numerically. A dash means the extract has no matching node. It establishes neither absence of silicon nor a usable address for probing. For example T8132 `nvme@40000` is bus-relative. The 154 power-controller rows include offsets within parent PMGRs. Never pass those offsets to a physical mapper directly.

Resolve the active board node, follow every parent `ranges`, decode address/size cells and the ordered `reg` tuples, then check `status`, power and clock dependencies. Distinguish SMC firmware RAM from SMC registers, DCP from DCPext, and PMGR power state registers from PMGR base windows. Preserve all fallback compatibles, most specific first, including generic bus identifiers. AICv2/v3 event MMIO can be in a separate resource. [Full catalog](catalog/mmio_map.toml)

## Core cross-SoC MMIO bases

| SoC | AIC | UART | PMGR | WDT | SMC | SART | ANS2 | DCP | GPU | SEP | ANE | AVD |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| T600x | 0x28e100000 | 0x39b200000 | — | 0x2922b0000 | 0x290400000 | 0x393c50000 | 0x393cc0000 | 0x38bc00000 | 0x406400000 | 0x396400000 | 0x285c04000 | — |
| T602x | 0x28e100000 | 0x39b200000 | — | 0x29e2c4000 | 0x2a2400000 | 0x34bc50000 | 0x34bcc0000 | 0x389c00000 | 0x406400000 | 0x396400000 | 0x284000000 | — |
| T6030 | 0x351000000 | 0x289200000 | 0x290e80000, 0x350700000, 0x350780000, 0x364280000 | 0x3642b0000 | 0x36c400000 | 0x38dc50000 | 0x38dcc0000 | 0x28ec00000 | 0x292400000 | — | — | 0x30b080000 |
| T6031 | 0x292400000 | 0x391200000 | — | 0x2a02d4000 | 0x2a4400000 | — | — | — | — | — | — | — |
| T6040 | — | — | 0x502290000 | — | — | — | — | — | 0x288000000 | — | — | — |
| T6041 | — | — | 0x502290000 | — | — | — | — | — | 0x288000000 | — | — | — |
| T6050 | 0x280400000 | 0x505200000 | 0x2300e80000 | 0x28836c000 | 0x28c600000 | 0x41dc50000 | 0x45dcc0000 | 0x48ae00000 | 0x2300000000 | 0x502600000 | 0x508000000 | 0x2309080000 |
| T8103 | 0x23b100000 | 0x235200000, 0x235208000 | 0x23b700000, 0x23d280000 | 0x23d2b0000 | 0x23e400000 | 0x27bc50000 | 0x27bcc0000 | 0x231c00000 | 0x206400000 | 0x242400000 | 0x26bc04000 | 0x269080000 |
| T8112 | 0x23b0c0000 | 0x235200000, 0x235208000 | 0x23b700000, 0x23d280000 | 0x23d2b0000 | 0x23e400000 | 0x27bc50000 | 0x27bcc0000 | 0x231c00000 | 0x206400000 | 0x25e400000 | 0x26a000000 | 0x269080000 |
| T8122 | 0x2d1000000 | 0x2a1200000 | 0x2d0700000, 0x2d0780000, 0x2e4280000 | 0x2e42b0000 | 0x2ec400000 | 0x30dc50000 | 0x30dcc0000 | 0x28ec00000 | 0x292400000 | 0x29e400000 | — | 0x289080000 |
| T8132 | 0x381000000 | 0x3ad200000 | 0x380700000, 0x388280000 | 0x3882b0000 | 0x38c600000 | 0x10000 | 0x40000 | — | — | 0x3aa600000 | — | — |
| T8140 | 0x301000000 | — | 0x300700000, 0x308280000 | 0x3082b0000 | 0x30c600000 | 0x38dc50000 | 0x3cdcc0000 | 0x412e00000 | 0x482600000 | 0x282600000 | 0x400000000 | 0x381080000 |
| T8142 | 0x381000000 | 0x3a5200000 | 0x380700000 | — | — | — | — | — | — | — | — | — |
| T8152 | 0x301000000 | 0x331200000 | — | 0x3082b0000 | 0x30c600000 | — | — | — | — | — | — | — |

## Per-SoC register and bus maps

Addresses are hexadecimal DT unit addresses. Repeated values preserve separate extract rows. Resolve the parent and reg size in the board tree.

### T600x

t600x-die0.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| ane | 0x285c04000 | apple,t6000-ane |
| dcp | 0x38bc00000 | apple,t6000-dcp, apple,dcp |
| gpu | 0x406400000 | apple,agx-g13s |
| i2c | 0x39b040000, 0x39b044000, 0x39b048000, 0x39b04c000, 0x39b050000, 0x39b054000 | apple,t6000-i2c, apple,i2c |
| interrupt-controller | 0x28e100000 | apple,t6000-aic, apple,aic2 |
| iommu | 0x285800000, 0x285810000, 0x285820000, 0x28e300000, 0x293808000, 0x3860e8000, 0x3860f4000, 0x3860fc000 | apple,t6000-dart |
| iommu | 0x38b304000, 0x38b30c000, 0x3952c0000, 0x40d030000, 0x40d040000, 0x581008000, 0x582008000, 0x583008000 | apple,t6000-dart |
| iommu | 0x584008000 | apple,t6000-dart |
| mca | 0x39b600000 | apple,t6000-mca, apple,mca |
| pcie | 0x590000000 | apple,t6000-pcie, apple,pcie |
| pinctrl | 0x290820000 | apple,t6000-pinctrl, apple,pinctrl |
| power-management | 0x28e20c000 | apple,t6000-pmgr-misc |
| sep | 0x396400000 | apple,sep |
| serial | 0x39b200000 | apple,s5l-uart |
| smc | 0x290400000 | apple,t6000-smc, apple,smc |
| spi | 0x39b104000, 0x39b108000, 0x39b10c000 | apple,t6000-spi, apple,spi |
| spi | 0x39b110000 | apple,t6000-spi, apple,t8103-spi |
| watchdog | 0x2922b0000 | apple,t6000-wdt, apple,wdt |

t600x-nvme.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| nvme | 0x393cc0000 | apple,t6000-nvme-ans2, apple,nvme-ans2 |
| sart | 0x393c50000 | apple,t6000-sart |

### T602x

t602x-die0.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| ane | 0x284000000 | apple,t6021-ane |
| dcp | 0x389c00000 | apple,t6020-dcp, apple,dcp |
| display-power | 0x290280000 | apple,t6020-display-power, apple,t8103-display-power |
| fifo | 0x2a9b14000 | apple,t6020-dockchannel, apple,dockchannel |
| gpu | 0x406400000 | apple,agx-g14s |
| i2c | 0x39b040000, 0x39b044000, 0x39b048000, 0x39b04c000, 0x39b050000, 0x39b054000, 0x39b058000, 0x39b05c000 | apple,t6020-i2c, apple,t8103-i2c |
| i2c | 0x39b060000 | apple,t6020-i2c, apple,t8103-i2c |
| interrupt-controller | 0x28e100000 | apple,t6020-aic, apple,aic2 |
| iommu | 0x285800000, 0x285810000, 0x285820000, 0x28e300000, 0x2a6808000, 0x2a9808000, 0x3860e8000, 0x3860f4000 | apple,t6020-dart, apple,t8110-dart |
| iommu | 0x3860fc000, 0x389304000, 0x38930c000, 0x394ac0000, 0x594000000, 0x595000000, 0x596000000, 0x597000000 | apple,t6020-dart, apple,t8110-dart |
| mailbox | 0x285408000 | apple,t6021-ane-mailbox, apple,asc-mailbox-v4 |
| mca | 0x39b600000 | apple,t6020-mca, apple,t8103-mca |
| pcie | 0x580000000 | apple,t6020-pcie |
| pinctrl | 0x2a2820000 | apple,t6020-pinctrl, apple,t8103-pinctrl |
| power-management | 0x28e20c000 | apple,t6020-pmgr-misc |
| sep | 0x396400000 | apple,sep |
| serial | 0x39b200000 | apple,s5l-uart |
| smc | 0x2a2400000 | apple,t6020-smc, apple,t8103-smc |
| spi | 0x39b104000, 0x39b108000, 0x39b110000 | apple,t6020-spi, apple,t8103-spi |
| watchdog | 0x29e2c4000 | apple,t6020-wdt, apple,t8103-wdt |

t602x-nvme.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| nvme | 0x34bcc0000 | apple,t6020-nvme-ans2, apple,t8103-nvme-ans2 |
| sart | 0x34bc50000 | apple,t6020-sart, apple,t6000-sart |

### T6030

t6030-dcp.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| dcp | 0x28ec00000 | apple,t6030-dcp |
| dcp | 0x2d2c00000, 0x2d6c00000 | apple,t6030-dcpext, apple,dcpext |
| display-power | 0x350724000 | apple,t6030-display-power |
| iommu | 0x28d304000, 0x28d30c000, 0x2d130c000, 0x2d530c000 | apple,t6030-dart, apple,t8110-dart |

t6030-gpu.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| gpu | 0x292400000 | apple,agx-t6030, apple,agx-g15x, apple,agx-g15s |
| mbox | 0x292408000 | apple,t6030-agx-asc-mailbox |

t6030.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| avd | 0x30b080000 | apple,t6030-avd, apple,t8122-avd |
| fifo | 0x37ab14000 | apple,t6030-dockchannel, apple,dockchannel |
| i2c | 0x289014000, 0x289018000, 0x28901c000, 0x289020000, 0x289028000, 0x289030000 | apple,t6030-i2c, apple,t8103-i2c |
| interrupt-controller | 0x351000000 | apple,t6030-aic3, apple,t8122-aic3 |
| iommu | 0x289004000, 0x2ca4a8000, 0x2ca4b4000, 0x2ca4bc000, 0x30b010000, 0x350300000, 0x374818000, 0x37a808000 | apple,t6030-dart, apple,t8110-dart |
| iommu | 0x594000000, 0x595000000, 0x596000000, 0x597000000, 0x702f00000, 0x702f80000, 0xb02f00000, 0xb02f80000 | apple,t6030-dart, apple,t8110-dart |
| iommu | 0xf02f00000, 0xf02f80000 | apple,t6030-dart, apple,t8110-dart |
| mca | 0x28b400000 | apple,t6030-mca, apple,t8103-mca |
| mux | 0x70304c000, 0xb0304c000, 0xf0304c000, 0x130304c000 | apple,t6030-display-crossbar, apple,t6020-display-crossbar |
| nvme | 0x38dcc0000 | apple,t6030-nvme-ans3, apple,t8103-nvme-ans2 |
| pcie | 0x580000000 | apple,t6030-pcie, apple,t6020-pcie |
| phy | 0x703000000, 0xb03000000, 0xf03000000, 0x1303000000 | apple,t6030-atcphy, apple,t8122-atcphy |
| pinctrl | 0x347100000, 0x3641f0000, 0x36c820000, 0x374824000 | apple,t6030-pinctrl, apple,t8103-pinctrl |
| power-management | 0x290e80000, 0x350700000, 0x350780000, 0x364280000 | apple,t6030-pmgr, apple,t8103-pmgr, syscon, simple-mfd |
| sart | 0x38dc50000 | apple,t6030-sart, apple,t6000-sart |
| serial | 0x289200000 | apple,s5l-uart |
| smc | 0x36c400000 | apple,t6030-smc, apple,t8103-smc |
| spi | 0x289104000 | apple,t6030-spi, apple,t8103-spi |
| usb | 0x702280000, 0xb02280000, 0xf02280000 | apple,t6030-dwc3, apple,t8103-dwc3 |
| watchdog | 0x3642b0000 | apple,t6030-wdt, apple,t8103-wdt |

### T6031

t6031-die0.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| fifo | 0x2acb14000 | apple,t6031-dockchannel, apple,dockchannel |
| i2c | 0x391010000, 0x391014000, 0x391018000, 0x39101c000, 0x391020000, 0x391024000, 0x391028000, 0x39102c000 | apple,t6031-i2c, apple,t8103-i2c |
| i2c | 0x391030000 | apple,t6031-i2c, apple,t8103-i2c |
| interrupt-controller | 0x292400000 | apple,t6031-aic3, apple,t8122-aic3 |
| iommu | 0x290300000, 0x2a8818000, 0x2ac808000, 0x38e4a8000, 0x38e4b4000, 0x38e4bc000, 0x594000000, 0x595000000 | apple,t6031-dart, apple,t8110-dart |
| iommu | 0x596000000, 0x597000000 | apple,t6031-dart, apple,t8110-dart |
| mca | 0x393400000 | apple,t6031-mca, apple,t8103-mca |
| pcie | 0x580000000 | apple,t6031-pcie, apple,t6020-pcie |
| pinctrl | 0x2a4820000 | apple,t6031-pinctrl, apple,t8103-pinctrl |
| serial | 0x391200000 | apple,s5l-uart |
| smc | 0x2a4400000 | apple,t6031-smc, apple,t8103-smc |
| spi | 0x391104000 | apple,t6031-spi, apple,t8103-spi |
| watchdog | 0x2a02d4000 | apple,t6031-wdt, apple,t8103-wdt |

### T6040

t6040.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| display-power | 0x5048a9c14 | apple,t6040-display-power, apple,t6041-display-power |
| gpu | 0x288000000 | apple,agx-t6040 |
| iommu | 0x301020000, 0x411000000, 0x521260000 | apple,t6041-dart, apple,t8110-dart |
| pinctrl | 0x50c824000 | apple,t6041-pinctrl, apple,t8103-pinctrl |
| pmic | 0xe | apple,abbey-pmic, apple,spmi-nvmem |
| power-management | 0x502290000 | apple,t6041-pmgr, apple,t8103-pmgr, syscon, simple-mfd |
| serial | 0x50883c000 | apple,dockchannel-uart |
| spi | 0x429110000 | apple,t6041-spi, apple,t8103-spi |

### T6041

t6041.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| gpu | 0x288000000 | apple,agx-t6041 |
| iommu | 0x285080000, 0x2850a0000, 0x301020000 | apple,t6041-dart, apple,t8110-dart |
| pmic | 0xb | apple,chapel-pmic, apple,spmi-nvmem |
| power-controller | 0x1b0, 0x2a0, 0x2a8, 0x2b0, 0x2b8, 0x2c0, 0x2c8, 0x328 | apple,t6041-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x330 | apple,t6041-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-management | 0x502290000 | apple,t6041-pmgr, apple,t8103-pmgr, syscon, simple-mfd |

### T6050

t6050-die0.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| i2c | 0x505014000, 0x505018000 | apple,t6050-i2c, apple,t8103-i2c |
| interrupt-controller | 0x280400000 | apple,t6050-aic3, apple,t8122-aic3 |
| iommu | 0x290fc0000, 0x382f00000, 0x382f80000, 0x38af00000, 0x38af80000, 0x410000000, 0x411000000, 0x412000000 | apple,t6050-dart, apple,t8110-dart |
| iommu | 0x413000000 | apple,t6050-dart, apple,t8110-dart |
| iommu | 0x41dc50000 | apple,t6050-sart |
| mux | 0x38324c000 | apple,t6050-display-crossbar, apple,t8142-display-crossbar |
| nvme | 0x45dcc0000 | apple,t6050-nvme-ans2 |
| pcie | 0x1cb0000000 | apple,t6050-pcie |
| pinctrl | 0x29c000000 | apple,t6050-pinctrl, apple,t8103-pinctrl |
| pinctrl | 0x290824000 | apple,t6050-pinctrl, apple,t8132-pinctrl |
| power-controller | 0x178, 0x180, 0x188, 0x190, 0x198, 0x1a0, 0x238, 0x240 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x248, 0x2a8, 0x2b0, 0x2b8, 0x2c8, 0x2d0, 0x2f8, 0x308 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x350, 0x410, 0x418, 0x420 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| serial | 0x288e3c000 | apple,dockchannel-uart |
| smc | 0x28c600000 | apple,t6050-smc |
| spi | 0x505118000 | apple,t6050-qspi, apple,t8140-qspi |
| usb | 0x382280000, 0x38a280000 | apple,t6050-dwc3, apple,t8103-dwc3 |
| watchdog | 0x28836c000 | apple,t6050-wdt, apple,t8103-wdt |

t6050-peripherals.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| aic-timebase | 0x280580000 | apple,t6050-aic-timebase, apple,aic-timebase |
| avd | 0x2309080000 | apple,t6050-avd, apple,t8142-avd |
| clock-controller | 0x280600000 | apple,t6050-pmgr-clocks, apple,pmgr-clocks |
| dcp | 0x48ae00000 | apple,t6050-dcp, apple,dcp |
| dcp | 0x302e00000, 0x306e00000, 0x392e00000 | apple,t6050-dcpext, apple,dcpext |
| dcp-expert | 0x2b23ac058, 0x3023ac058, 0x3063ac058, 0x3923ac058, 0x48a3ac058 | apple,t6050-dcp-expert, apple,dcp-expert |
| dma-controller | 0x2b2140000, 0x302140000, 0x306140000, 0x392140000 | apple,t6050-display-admac |
| dma-controller | 0x410030000, 0x411030000, 0x412030000, 0x413030000 | apple,t6050-pcie-piodma, apple,pcie-piodma |
| dma-controller | 0x2a4068000, 0x2ac068000, 0x384068000, 0x38c068000 | apple,t6050-pciec-piodma, apple,pciec-piodma |
| gpu | 0x2300000000 | apple,agx-t6050 |
| i2c | 0x505010000, 0x50501c000, 0x505020000, 0x505024000, 0x505028000, 0x50502c000, 0x505030000 | apple,t6050-i2c, apple,t8103-i2c |
| iommu | 0x2841a0000, 0x2889a0000, 0x2a2f00000, 0x2a2f80000, 0x2a4000000, 0x2ac000000, 0x2b2180000, 0x302180000 | apple,t6050-dart, apple,t8110-dart |
| iommu | 0x302300000, 0x302340000, 0x306180000, 0x306300000, 0x306340000, 0x384000000, 0x38c000000, 0x392180000 | apple,t6050-dart, apple,t8110-dart |
| iommu | 0x392300000, 0x392340000, 0x395d60000, 0x411000000, 0x48a180000, 0x48a300000, 0x48a340000, 0x48d020000 | apple,t6050-dart, apple,t8110-dart |
| iommu | 0x500b80000, 0x505060000, 0x509800000, 0x509820000, 0x509840000, 0x5828c0000, 0x5828e0000, 0x582900000 | apple,t6050-dart, apple,t8110-dart |
| iommu | 0x2281020000, 0x2283080000, 0x22830a0000, 0x2285260000, 0x2309020000, 0x230b020000, 0x23a1260000, 0x23a3080000 | apple,t6050-dart, apple,t8110-dart |
| iommu | 0x23a30a0000 | apple,t6050-dart, apple,t8110-dart |
| mux | 0x2a324c000, 0x2ab24c000, 0x38b24c000 | apple,t6050-display-crossbar, apple,t8142-display-crossbar |
| neural-processor | 0x508000000 | apple,t6050-ane |
| pinctrl | 0x2881e4000 | apple,t6050-pinctrl, apple,t8103-pinctrl |
| power-controller | 0x0, 0x58, 0x88, 0x98, 0xa0, 0xa8, 0xb0, 0xb8 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0xc0, 0xc8, 0xd0, 0xd8, 0xe0, 0xe8, 0xf0, 0xf8 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x100, 0x100, 0x100, 0x100, 0x108, 0x108, 0x110, 0x110 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x110, 0x118, 0x120, 0x128, 0x128, 0x130, 0x130, 0x138 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x140, 0x148, 0x148, 0x150, 0x150, 0x158, 0x158, 0x178 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x180, 0x188, 0x190, 0x198, 0x1a0, 0x1a8, 0x1a8, 0x1b0 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x1b0, 0x1b8, 0x1c0, 0x1c8, 0x1d0, 0x1d8, 0x1d8, 0x1e0 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x1e0, 0x1f0, 0x1f0, 0x1f8, 0x1f8, 0x200, 0x208, 0x208 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x240, 0x248, 0x250, 0x258, 0x258, 0x268, 0x270, 0x270 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x278, 0x280, 0x280, 0x288, 0x288, 0x290, 0x290, 0x298 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x298, 0x2a0, 0x2a8, 0x2c0, 0x2c0, 0x2d8, 0x2d8, 0x2e0 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x2e8, 0x2e8, 0x2f0, 0x2f0, 0x2f8, 0x300, 0x300, 0x310 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x318, 0x330, 0x338, 0x338, 0x340, 0x340, 0x348, 0x350 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x358, 0x360, 0x360, 0x398, 0x3a0, 0x3a8, 0x3c8, 0x3f8 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x3f8, 0x400, 0x408, 0x8000, 0x8008, 0x8010, 0x8018, 0x8020 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-controller | 0x8028, 0x8030, 0x8038, 0x8040, 0x8048 | apple,t6050-pmgr-pwrstate, apple,t8103-pmgr-pwrstate |
| power-management | 0x2300e80000 | apple,t6050-pmgr, apple,t8103-pmgr, syscon, simple-mfd |
| sep | 0x502600000 | apple,t6050-sep, apple,sep |
| serial | 0x505200000 | apple,t6050-uart, apple,s5l-uart |
| spi | 0x505108000, 0x50510c000, 0x505110000 | apple,t6050-spi, apple,t8103-spi |
| usb | 0x2a2280000 | apple,t6050-dwc3, apple,t8103-dwc3 |

### T8103

t8103.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| ane | 0x26bc04000 | apple,t8103-ane |
| avd | 0x269080000 | apple,t8103-avd |
| dcp | 0x231c00000 | apple,t8103-dcp, apple,dcp |
| dcp | 0x271c00000 | apple,t8103-dcpext, apple,dcpext |
| display-pipe | 0x228200000 | apple,t8103-display-pipe, apple,h7-display-pipe |
| display-power | 0x23b700000 | apple,t8103-display-power |
| dsi | 0x228600000 | apple,t8103-display-pipe-mipi, apple,h7-display-pipe-mipi |
| gpu | 0x206400000 | apple,agx-t8103, apple,agx-g13g |
| i2c | 0x235010000, 0x235014000, 0x235018000, 0x23501c000, 0x235020000 | apple,t8103-i2c, apple,i2c |
| i2s | 0x238400000 | apple,t8103-mca, apple,mca |
| interrupt-controller | 0x23b100000 | apple,t8103-aic, apple,aic |
| iommu | 0xa80000, 0xa80000, 0x228304000, 0x22c0e8000, 0x22c0f4000, 0x22c0fc000, 0x231304000, 0x23130c000 | apple,t8103-dart |
| iommu | 0x235004000, 0x2412c0000, 0x24a808000, 0x269010000, 0x26b800000, 0x26b810000, 0x26b820000, 0x271304000 | apple,t8103-dart |
| iommu | 0x27130c000, 0x382f00000, 0x382f80000, 0x502f00000, 0x502f80000, 0x681008000, 0x682008000, 0x683008000 | apple,t8103-dart |
| iommu | 0x27bc50000 | apple,t8103-sart |
| iommu | 0x3a1008000, 0x521008000 | apple,t8103-usb4-dart |
| mux | 0x38304c000, 0x50304c000 | apple,t8103-display-crossbar |
| nvme | 0x27bcc0000 | apple,t8103-nvme-ans2, apple,nvme-ans2 |
| pcie | 0x690000000 | apple,t8103-pcie, apple,pcie |
| pcie | 0x3b0000000, 0x530000000 | apple,t8103-pciec |
| phy | 0x383000000, 0x503000000 | apple,t8103-atcphy |
| pinctrl | 0x23c100000, 0x23d1f0000, 0x23e820000, 0x24a820000 | apple,t8103-pinctrl, apple,pinctrl |
| power-management | 0x23b700000, 0x23d280000 | apple,t8103-pmgr, apple,pmgr, syscon, simple-mfd |
| power-management | 0x23b058000 | apple,t8103-pmgr-misc |
| sep | 0x242400000 | apple,sep |
| serial | 0x235200000, 0x235208000 | apple,s5l-uart |
| smc | 0x23e400000 | apple,t8103-smc, apple,smc |
| spi | 0x235100000, 0x235104000, 0x235108000, 0x23510c000 | apple,t8103-spi, apple,spi |
| usb | 0x382280000, 0x502280000 | apple,t8103-dwc3 |
| watchdog | 0x23d2b0000 | apple,t8103-wdt, apple,wdt |

### T8112

t8112.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| ane | 0x26a000000 | apple,t8112-ane |
| avd | 0x269080000 | apple,t8112-avd |
| dcp | 0x231c00000 | apple,t8112-dcp, apple,dcp |
| dcp | 0x271c00000 | apple,t8112-dcpext, apple,dcpext |
| display-pipe | 0x228200000 | apple,t8112-display-pipe, apple,h7-display-pipe |
| display-power | 0x23b700000 | apple,t8112-display-power, apple,t8103-display-power |
| dma | 0x3a2000000, 0x522000000 | apple,t8112-pciec-piodma, apple,pciec-piodma |
| dsi | 0x228600000 | apple,t8112-display-pipe-mipi, apple,h7-display-pipe-mipi |
| fifo | 0x24eb14000 | apple,t8112-dockchannel, apple,dockchannel |
| gpu | 0x206400000 | apple,agx-t8112, apple,agx-g14g |
| i2c | 0x235010000, 0x235014000, 0x235018000, 0x23501c000, 0x235020000 | apple,t8112-i2c, apple,i2c |
| i2s | 0x238400000 | apple,t8112-mca, apple,mca |
| interrupt-controller | 0x23b0c0000 | apple,t8112-aic, apple,aic2 |
| iommu | 0x228304000, 0x22c4a8000, 0x22c4b4000, 0x22c4bc000, 0x235004000, 0x23b300000, 0x269010000, 0x382f00000 | apple,t8110-dart |
| iommu | 0x382f80000, 0x3a1008000, 0x502f00000, 0x502f80000, 0x521008000, 0x681008000, 0x682008000, 0x683008000 | apple,t8110-dart |
| iommu | 0x684008000 | apple,t8110-dart |
| iommu | 0x231304000, 0x23130c000, 0x24a808000, 0x24e808000, 0x25d2c0000, 0x267030000, 0x267040000, 0x26b800000 | apple,t8112-dart, apple,t8110-dart |
| iommu | 0x26b810000, 0x26b820000, 0x271304000, 0x27130c000 | apple,t8112-dart, apple,t8110-dart |
| mailbox | 0x26b408000 | apple,t8112-ane-mailbox, apple,asc-mailbox-v4 |
| mux | 0x38304c000, 0x50304c000 | apple,t8112-display-crossbar, apple,t8103-display-crossbar |
| nvme | 0x27bcc0000 | apple,t8112-nvme-ans2, apple,nvme-ans2 |
| pcie | 0x690000000 | apple,t8112-pcie, apple,pcie |
| pcie | 0x3b0000000, 0x530000000 | apple,t8112-pciec, apple,t8103-pciec |
| phy | 0x383000000, 0x503000000 | apple,t8112-atcphy, apple,t8103-atcphy |
| pinctrl | 0x23c100000, 0x23d1f0000, 0x23e820000, 0x24a820000 | apple,t8112-pinctrl, apple,pinctrl |
| power-management | 0x23b700000, 0x23d280000 | apple,t8112-pmgr, apple,pmgr, syscon, simple-mfd |
| sart | 0x27bc50000 | apple,t8112-sart, apple,t6000-sart |
| sep | 0x25e400000 | apple,sep |
| serial | 0x235200000, 0x235208000 | apple,s5l-uart |
| smc | 0x23e400000 | apple,t8112-smc, apple,smc |
| spi | 0x235104000, 0x235108000, 0x23510c000 | apple,t8112-spi, apple,spi |
| spi | 0x235110000 | apple,t8112-spi, apple,t8103-spi |
| usb | 0x382280000, 0x502280000 | apple,t8112-dwc3, apple,t8103-dwc3 |
| watchdog | 0x23d2b0000 | apple,t8112-wdt, apple,wdt |

### T8122

t8122-dcp.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| dcp | 0x28ec00000 | apple,t8122-dcp |
| dcp | 0x31ac00000 | apple,t8122-dcpext, apple,dcpext |
| display-power | 0x2d0724000 | apple,t8122-display-power |
| iommu | 0x28d304000, 0x28d30c000, 0x319304000, 0x31930c000 | apple,t8122-dart, apple,t8110-dart |

t8122-gpu.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| gpu | 0x292400000 | apple,agx-t8122 |
| mbox | 0x292408000 | apple,t8122-agx-asc-mailbox |

t8122.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| avd | 0x289080000 | apple,t8122-avd |
| fifo | 0x2fab14000 | apple,t8122-dockchannel, apple,dockchannel |
| i2c | 0x2a1010000, 0x2a1014000, 0x2a1018000, 0x2a101c000, 0x2a1020000 | apple,t8122-i2c, apple,t8103-i2c |
| i2s | 0x2a3400000 | apple,t8122-mca, apple,t8103-mca |
| interrupt-controller | 0x2d1000000 | apple,t8122-aic3 |
| iommu | 0xa80000, 0xa80000, 0x289010000, 0x29cac0000, 0x2a1004000, 0x2a64a8000, 0x2a64b4000, 0x2a64bc000 | apple,t8122-dart, apple,t8110-dart |
| iommu | 0x2d0300000, 0x2f4818000, 0x2fa808000, 0x594000000, 0x595000000, 0x596000000, 0x597000000, 0x702f00000 | apple,t8122-dart, apple,t8110-dart |
| iommu | 0x702f80000, 0xb02f00000, 0xb02f80000 | apple,t8122-dart, apple,t8110-dart |
| mux | 0x70304c000, 0xb0304c000 | apple,t8122-display-crossbar, apple,t6020-display-crossbar |
| nvme | 0x30dcc0000 | apple,t8122-nvme-ans2, apple,t8103-nvme-ans2 |
| pcie | 0x580000000 | apple,t8122-pcie, apple,t6020-pcie |
| phy | 0x703000000, 0xb03000000 | apple,t8122-atcphy |
| pinctrl | 0x2c7100000, 0x2e41f0000, 0x2ec820000, 0x2f4824000 | apple,t8122-pinctrl, apple,t8103-pinctrl |
| power-management | 0x2d0700000, 0x2d0780000, 0x2e4280000 | apple,t8122-pmgr, apple,t8103-pmgr, syscon, simple-mfd |
| sart | 0x30dc50000 | apple,t8122-sart, apple,t6000-sart |
| sep | 0x29e400000 | apple,sep |
| serial | 0x2a1200000 | apple,s5l-uart |
| smc | 0x2ec400000 | apple,t8122-smc, apple,t8103-smc |
| spi | 0x2a1104000, 0x2a1108000 | apple,t8122-spi, apple,t8103-spi |
| usb | 0x702280000, 0xb02280000 | apple,t8122-dwc3, apple,t8103-dwc3 |
| watchdog | 0x2e42b0000 | apple,t8122-wdt, apple,t8103-wdt |

### T8132

t8132.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| fifo | 0x394b14000 | apple,t8132-dockchannel, apple,dockchannel |
| i2c | 0x3ad010000, 0x3ad014000, 0x3ad018000, 0x3ad01c000, 0x3ad020000 | apple,t8132-i2c, apple,t8103-i2c |
| interrupt-controller | 0x381000000 | apple,t8132-aic3, apple,t8122-aic3 |
| iommu | 0x394800000 | apple,t8110-dart |
| iommu | 0x380300000, 0x390f00000, 0x3a8c80000, 0x402f00000, 0x402f80000, 0x40af00000, 0x40af80000, 0x48e8c0000 | apple,t8132-dart, apple,t8110-dart |
| iommu | 0x48e8e0000, 0x48e900000, 0x490000000 | apple,t8132-dart, apple,t8110-dart |
| iommu | 0x10000 | apple,t8132-sart, apple,t6000-sart |
| mux | 0x40304c000, 0x40b04c000 | apple,t8132-display-crossbar |
| nvme | 0x40000 | apple,t8132-nvme-ans2, apple,t8103-nvme-ans2 |
| pcie | 0x1cb0000000 | apple,t8132-pcie |
| phy | 0x402a90000, 0x40aa90000 | apple,t8132-atcphy |
| pinctrl | 0x3881f0000, 0x38c820000, 0x390824000, 0x39a000000 | apple,t8132-pinctrl, apple,t8103-pinctrl |
| power-management | 0x380700000, 0x388280000 | apple,t8132-pmgr, apple,t8103-pmgr, syscon, simple-mfd |
| sep | 0x3aa600000 | apple,sep |
| serial | 0x38812c000 | apple,dockchannel-uart |
| serial | 0x3ad200000 | apple,s5l-uart |
| smc | 0x38c600000 | apple,t8132-smc, apple,t8103-smc |
| spi | 0x3ad118000 | apple,t8132-qspi |
| spi | 0x3ad108000 | apple,t8132-spi, apple,t8103-spi |
| usb | 0x402280000, 0x40a280000 | apple,t8132-dwc3 |
| watchdog | 0x3882b0000 | apple,t8132-wdt, apple,t8103-wdt |

### T8140

t8140.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| ane | 0x400000000 | apple,t8140-ane |
| ane-firmware-data | 0x0 | apple,asc-mem |
| ane-firmware-text | 0x0 | apple,asc-mem |
| avd | 0x381080000 | apple,t8140-avd |
| dcp | 0x412e00000 | apple,t8140-dcp, apple,dcp |
| display-crossbar | 0x40b04c000 | apple,t6020-display-crossbar |
| display-power | 0x3028a9c14 | apple,t8140-display-power |
| fifo | 0x314b14000 | apple,t8140-dockchannel, apple,dockchannel |
| gpu | 0x482600000 | apple,agx-t8140 |
| i2c | 0x385010000, 0x385018000 | apple,t8140-i2c, apple,t8103-i2c |
| interrupt-controller | 0x301000000 | apple,t8140-aic3, apple,t8122-aic3 |
| iommu | 0x401800000, 0x401820000, 0x401840000 | apple,t8140-ane-dart, apple,t8140-dart, apple,t8110-dart |
| iommu | 0x280b80000, 0x285080000, 0x2850a0000, 0x289080000, 0x2890a0000, 0x28d020000, 0x28d080000, 0x295020000 | apple,t8140-dart, apple,t8110-dart |
| iommu | 0x300300000, 0x310fc0000, 0x314800000, 0x3228c0000, 0x3228e0000, 0x322900000, 0x381020000, 0x390000000 | apple,t8140-dart, apple,t8110-dart |
| iommu | 0x40af00000, 0x40af80000, 0x412300000, 0x412320000, 0x412340000, 0x416300000, 0x416340000 | apple,t8140-dart, apple,t8110-dart |
| iommu | 0x38dc50000 | apple,t8140-sart, apple,t6000-sart |
| nvme | 0x3cdcc0000 | apple,t8140-nvme-ans2, apple,t8132-nvme-ans2 |
| pcie | 0x1cb0000000 | apple,t8140-pcie |
| performance-controller | 0x1 | apple,t8140-clpc |
| phy | 0x40b000000 | apple,t8140-atcphy |
| pinctrl | 0x31a000000 | apple,t8140-pinctrl, apple,t8103-pinctrl |
| power-management | 0x300700000, 0x308280000 | apple,t8140-pmgr, apple,t8103-pmgr, syscon, simple-mfd |
| sep | 0x282600000 | apple,sep |
| serial | 0x30812c000 | apple,dockchannel-uart |
| smc | 0x30c600000 | apple,t8140-smc, apple,t8103-smc |
| spi | 0x385110000 | apple,t8140-qspi |
| spi | 0x385108000, 0x38510c000 | apple,t8140-spi, apple,t8103-spi |
| usb | 0x40a280000 | apple,t8140-dwc3, apple,t8103-dwc3 |
| watchdog | 0x3082b0000 | apple,t8140-wdt, apple,t8103-wdt |

### T8142

t8142.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| interrupt-controller | 0x381000000 | apple,t8142-aic3, apple,t8122-aic3 |
| iommu | 0x286300000, 0x286340000, 0x380300000, 0x390fc0000, 0x394800000, 0x402f00000, 0x40af00000, 0x488000000 | apple,t8142-dart, apple,t8110-dart |
| iommu | 0x501020000 | apple,t8142-dart, apple,t8110-dart |
| power-management | 0x380700000 | apple,t8142-pmgr, apple,t8103-pmgr, syscon, simple-mfd |
| serial | 0x38812c000 | apple,dockchannel-uart |
| serial | 0x3a5200000 | apple,s5l-uart |

### T8152

t8152.dtsi

| Node type | Unit addresses | Compatibles in probe order |
|---|---|---|
| i2c | 0x331014000, 0x33101c000 | apple,t8152-i2c, apple,t8103-i2c |
| interrupt-controller | 0x301000000 | apple,t8152-aic3, apple,t8122-aic3 |
| iommu | 0x388000000 | apple,t8152-dart, apple,t8110-dart |
| mailbox | 0x314710080 | apple,t8152-mtp-mailbox, apple,t8152-smc-mailbox |
| mailbox | 0x30c710080 | apple,t8152-smc-mailbox |
| pinctrl | 0x31a000000 | apple,t8152-pinctrl, apple,t8140-pinctrl |
| serial | 0x30812c000 | apple,dockchannel-uart |
| serial | 0x331200000 | apple,s5l-uart |
| smc | 0x30c600000 | apple,t8152-smc |
| smc-firmware | 0x30de00000 | unreported |
| watchdog | 0x3082b0000 | apple,t8152-wdt, apple,t8103-wdt |

## Open Unknowns & Active RE Frontier

[UNKNOWN] The extract does not contain parent paths, reg lengths, secondary reg tuples or a separate WDT_SEC label. Confirm those in a board-specific public tree before touching them. Empty DTSI include sections contribute no records.

## Revision Log

- 2026-12-06 · r1 · Preserved the 26 DTSI section baseline, including bus-relative and repeated unit addresses.
