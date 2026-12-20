---
doc_id: amd.pci-discovery-and-ip-table
platform: amd
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Public AMD IP Discovery binary format and PCIe BAR layout, 2026-12-06"
applies_to: "All AMD GPUs (PCI vendor 0x1002), GFX9..GFX12"
---

# PCI Discovery and VRAM IP Discovery Binary Table

AMD GPUs expose a uniform PCIe BAR layout across both embedded APUs (sitting behind an internal PCIe root bridge on the SoC) and discrete Navi add-in cards. Modern ASICs (Navi 1x/2x/3x/4x and Van Gogh / Rembrandt / Phoenix / Strix APUs) place a self-describing **IP Discovery binary table** at the top of VRAM so one driver binary can locate every hardware IP block dynamically without hard-coding per-SKU MMIO bases.

## PCIe configuration and BAR map

| BAR | Type | Cache mode | Purpose |
|---|---|---|---|
| BAR0 | 64-bit Prefetchable (`bars[0]`) | Write-Combining (WC) | VRAM / APU carved-out UMA framebuffer aperture (256 MiB..32 GiB with Resizable BAR) |
| BAR2 | 64-bit Prefetchable (`bars[2]`) | Write-Combining / UC | 64-bit Ring Doorbell aperture (CP GFX, Compute MEC, SDMA0..N, IH) |
| BAR4 | 32-bit I/O (optional) | I/O | Legacy VGA I/O port window (unused by MakepadOS) |
| BAR5 | 32-bit Non-prefetchable (`bars[5]`) | Uncached (UC) | Primary MMIO register aperture (512 KiB..1 MiB on GFX9..12) |

Before accessing BARs, ensure PCI `COMMAND` enables `MEM_SPACE` (`1 << 1`) and `BUS_MASTER` (`1 << 2`), and disables legacy `INTX` (`1 << 10`) when MSI/MSI-X is active.

## Locating VRAM size and the IP Discovery table

1. Read `RCC_CONFIG_MEMSIZE` (byte offset `0x5428` in BAR5, or `MM_INDEX`/`MM_DATA` indirect access if above BAR5 size) which reports installed/carved-out VRAM size in MiB. On APUs where UEFI carved out e.g. 512 MiB or 2 GiB of system RAM as UMA VRAM, `CONFIG_MEMSIZE` matches BAR0's usable VRAM span.
2. The IP Discovery binary table resides at `VRAM_SIZE - 64 KiB` (`DISCOVERY_TMR_OFFSET_FROM_TOP = 0x1_0000`, up to `64 KiB`, with the discovery tables inside the first `10 KiB`).
3. If BAR0 maps the full VRAM aperture (standard on APUs and Resizable-BAR dGPUs), read the 64 KiB window directly from BAR0. If BAR0 is smaller than `VRAM_SIZE` (256 MiB non-ReBAR dGPU), read via `MM_INDEX` (`0x0000`, with bit 31 = VRAM aperture select) / `MM_INDEX_HI` (`0x0018`) / `MM_DATA` (`0x0004`).

## Binary table layout (little-endian)

### Outer `binary_header` (at offset `0`)

| Offset | Type | Field | Contract |
|---|---|---|---|
| `0x00` | `u32` | `binary_signature` | Must equal `0x0028_2114` (`BINARY_SIGNATURE`) |
| `0x04` | `u16` | `version_major` | Major table format version (`1`) |
| `0x06` | `u16` | `version_minor` | Minor version |
| `0x08` | `u16` | `binary_checksum` | 16-bit unsigned byte sum of `bytes[0x0A..binary_size]` |
| `0x0A` | `u16` | `binary_size` | Total valid bytes in binary container |
| `0x0C` | `u32` | `table_list[0..6]` | Each `table_info` is 8 bytes: `offset: u16`, `checksum: u16`, `size: u16`, `padding: u16` |

Table indices:
- `0`: `IP_DISCOVERY` (register segment base addresses and IP versions)
- `1`: `GC` (`gc_info_v1_x` / `v2_x`: Shader Engine, Shader Array, CU/WGP counts, wave size)
- `2`: `HARVEST_INFO` (fused-off/harvested IP instances)
- `3`: `VCN_INFO` (video codec engine capabilities)
- `4`: `MALL_INFO` (Infinity Cache size and ways on Navi 2x/3x/4x)

### Inner `ip_discovery_header` (at `table_list[0].offset`)

| Offset | Type | Field | Contract |
|---|---|---|---|
| `0x00` | `u32` | `signature` | `0x4950_4449` (`"IDPI"` in little-endian) |
| `0x04` | `u16` | `version` | `2` (`ip_v3` records) or `3` (`ip_v4` records) |
| `0x06` | `u16` | `info_size` | Size in bytes of the IP discovery section |
| `0x08` | `u32` | `id` | ASIC identifier |
| `0x0C` | `u16` | `num_dies` | Number of dies (`1` for monolithic APUs/dGPUs, `>=1` for chiplet Navi 31/32) |
| `0x0E` | `u16` | `die_info[16]` | Each entry: `die_id: u16`, `die_offset: u16` (offset from start of binary) |

### Per-die `die_header` and `ip_v3` / `ip_v4` records

Each `die_header` has `die_id: u16`, `num_ips: u16`, followed by `num_ips` variable-length records:

| Field | Size | Notes |
|---|---|---|
| `hw_id` | `u16` | Canonical HWID (`GC=1`, `SDMA0=2`, `HDP=13`, `NBIF=15`, `MMHUB=21`, `MP0=22`, `MP1=23`, `DCN=30`, `OSSSYS=32`) |
| `instance_number` | `u8` | Instance index (`0..N`) |
| `num_base_address` | `u8` | Number of 32-bit DWORD segment bases following (`1..=5`) |
| `major`, `minor`, `revision` | `u8` x 3 | Hardware IP version (e.g. `11.0.1` for Phoenix GC) |
| `harvest_and_flags` | `u8` (`ip_v3`) or `u8 + u32` (`ip_v4`) | Harvest bits (`ip_v4` adds a 4-byte `sub_revision`/flags field before `base_address[]`) |
| `base_address[num_base_address]` | `u32` each | **DWORD register offset** in BAR5; multiply by 4 for byte offset |

## Pre-discovery GFX9 static fallback

Raven (`0x15DD`), Picasso (`0x15D8`), Renoir (`0x1636`), Lucienne (`0x164C`), and Cezanne (`0x1638`) predate the VRAM IP Discovery table. `makepad_os_amd::discovery::IpDiscoveryMap::static_fallback(AmdGpuFamily::Gfx9Vega)` supplies their verified SOC15 segment bases:
- `GC` seg0: `0x0000_2000` dwords (`0x0000_8000` bytes), seg1: `0x0000_A000` dwords (`0x0002_8000` bytes)
- `SDMA0` seg0: `0x0000_1260` dwords (`0x0000_4980` bytes)
- `MMHUB` seg0: `0x0001_A000` dwords (`0x0006_8000` bytes)
- `NBIF` seg0: `0x0000_0000` dwords (`0x0000_0000` bytes)
- `HDP` seg0: `0x0000_0F20` dwords (`0x0000_3C80` bytes)
- `DCN` seg0: `0x0000_00C0` dwords (`0x0000_0300` bytes)

## Open Unknowns & Active RE Frontier

- [PROVISIONAL] On multi-die chiplet GPUs (Navi 31/32, Strix Halo), `die_id > 0` records may duplicate `SDMA` and `UMC` instances; single-die `die_id == 0` is primary for graphics and display.
- [UNKNOWN] Exact AtomBIOS scratch register conventions for GOP-disabled headless boards without an active display require capture on physical embedded hardware.

## Revision Log

- 2026-12-06 · r1 · Documented PCIe BAR layout, VRAM-top IP Discovery binary format, and GFX9 static fallback segments.
