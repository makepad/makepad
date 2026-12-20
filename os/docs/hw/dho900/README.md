---
doc_id: dho900.index
platform: dho900
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "MakepadOS b15883ea72, DHO924S board drivers"
applies_to: "Rigol DHO924S with RK3399 and XC7Z015"
---

# Rigol DHO924S hardware library

The RK3399 runs the kernel, display, networking and user interface. The Xilinx XC7Z015 acquisition FPGA owns the digitiser, trigger, sample DDR3 and readout. A 1.25 GHz LMX2582 clock and four RT1642 front ends serve the analogue channels. PCIe connects the instrument to host DMA. The touch controller and front-panel MCU have independent I2C and UART paths.

## Safe boot and handoff

1. Map the SoC peripheral aperture as device memory. **Drive GPIO4_A5 high immediately** using GPIO4 data bit 5, then set its output direction. Do this before logging, allocation, link training or any operation that can wait. Leave the fan running through failures and warm boots.
2. Arm the DesignWare watchdog and measure its input rate against the architectural counter. Configure both TSADC comparators for hardware shutdown via the CRU. The landed calibration maps 120 °C to code 677. CPU and GPU protection must work even when the kernel stops scheduling.
3. Preserve TrustZone, crash storage, interrupt-controller tables, live kernel and FDT memory. Bring up UART, GICv3 and the timer. Delay instrument acquisition until the correct FPGA image, clock and sample-memory checks succeed.
4. Iterate with RAM-only kexec. Verify the authorised image, reserve a disjoint destination and prepare the trampoline while the old kernel can still return a verdict. Drain its final acknowledgement, stop DMA, mask timers and interrupts and park other cores. Preserve pstore and the physical FDT. Failed quiescence takes the reset path. The boot media and FPGA flash remain outside the kexec operation.
5. The first kernel comes from the stock Linux with kexec-tools: `kexec -c -l Image --dtb=<tree> --mem-min=0x40000000`, then `kexec -e`. The tree's bootargs carry the `mkp_ip`, `mkp_gw`, `mkp_mac` and `mkp_ota_key` identity (`dho900-img patch-dtb`). Never load with `kexec -s`: `kexec_file_load` ignores `--dtb` and hands over the running kernel's own tree with its bootargs removed. The kernel then boots without that identity, logs `[net] no mkp_ip ...`, cannot be reached for OTA, and resets only through the 120 s no-peer recovery.
6. Every kernel line is also written to the stock kernels' ramoops console zone (`0x130000`, Linux `persistent_ram` format; the crash record keeps the 128 KiB dump record before it). After a hang and a watchdog reset or warm power cycle, the next stock boot shows the last MakepadOS console in `/sys/fs/pstore/console-ramoops-0`. Read that file rather than `/dev/mem`: a `/dev/mem` read of the ramoops range has panicked the stock Android kernel.

## Driver index

| Landed consumer | Register or protocol contract |
|---|---|
| rk3399_soc, kernel/rk3399_boot and pstore_console | [Device aperture, pins, card and thermal shutdown](rk3399-soc-io-map.md) |
| rk3399_pcie_xdma | [PCIe and DMA](rk3399-soc-io-map.md#pcie-and-dma) |
| rk3399_display | [Display heads and GPU](rk3399-soc-io-map.md#display-and-usb-host) |
| rk3399_net_usb, gmac_safe, ota_safe and kexec | [GMAC, USB and RAM handoff](rk3399-soc-io-map.md) |
| dho900_fpga | [Clock, front end, calibration, trigger and transfer](dho900-fpga-instrument-map.md) |
| dho900_input | [Panel and touch reports](dho900-fpga-instrument-map.md#front-panel-and-touch) |

[COMMUNITY-RE] Unless a narrower evidence tag appears, these tables describe the landed clean-room driver's board contract. Mock results establish expected register transactions. Board identity, peripheral topology and SoC addresses can also be compared with the public RK3399 DT.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Record physical validation by board revision, FPGA version and stage. A register definition or a green host test alone cannot promote a sequence to [VERIFIED-HW].

## Revision Log

- 2026-12-06 · r1 · Linked the host and instrument contracts and recorded the fan, shutdown and handoff invariants.
