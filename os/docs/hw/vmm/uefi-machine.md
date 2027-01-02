---
doc_id: vmm.uefi-machine
platform: vmm
last_verified: 2026-12-30
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Intel SDM vol. 3, JEDEC CFI (JESD68), Intel Q35 MCH and ICH9 datasheets, PCI Express Base, UEFI/ACPI, DMTF SMBIOS 3.x, and the public fw_cfg and Bochs DISPI interface descriptions"
applies_to: "MakepadOS VMM x86-64 machine that starts UEFI firmware (os/vmm/src/boot_uefi.rs)"
---

# UEFI machine: board interfaces a firmware finds

Hardware and interface facts for a virtual x86-64 board that starts UEFI firmware built for virtual machines. Only register addresses, bit positions, identifiers and record layouts are listed. Integers are little-endian unless marked `be`. "This machine" marks what `os/vmm` implements, where that is a choice or a subset.

---

## 1. Reset vector and flash window

### 1.1 Processor state after reset

| State | Value |
|---|---|
| CS | selector `0xF000`, base `0xFFFF_0000`, limit `0xFFFF` |
| RIP | `0xFFF0` |
| RFLAGS | `0x2` |
| CR0 | `0x6000_0010` (real mode, caches off) |
| First fetch | physical `0xFFFF_FFF0`, 16 bytes below 4 GiB |

The CS base stays `0xFFFF_0000` until CS is loaded again. Application processors wait for INIT and SIPI; a SIPI with vector `V` starts them at `V << 12`.

A hypervisor needs unrestricted guest mode (Intel VMX) or real-mode guests (AMD SVM) to run this state directly.

### 1.2 Flash below 4 GiB

| Range | Contents |
|---|---|
| ends at `0x1_0000_0000` | firmware code; its last 16 bytes are the reset vector |
| ends where the code starts | firmware variable store |

This machine allows 16 MiB for both, and keeps `0xFC00_0000..0x1_0000_0000` for the board: the flash, the I/O APIC (`0xFEC0_0000`), the TPM and the local APIC (`0xFEE0_0000`).

### 1.3 Intel command set (CFI primary command set `0x0001`)

| First write | Second write | Operation |
|---:|---:|---|
| `0xFF` | | read array |
| `0x70` | | read status register |
| `0x50` | | clear status register |
| `0x90` | | read identifier: manufacturer at 0, device at 1, block lock state at block + 2 |
| `0x98` | | CFI query |
| `0x40` or `0x10` | data | program |
| `0x20` | `0xD0` | erase block |
| `0xE8` | count − 1, data…, `0xD0` | buffered program |
| `0x60` | `0x01` / `0xD0` | lock / unlock block |
| `0xB0` | | suspend |

Programming only changes ones to zeros. Erasing sets a block to ones. After a program or erase, reads return the status register until another command.

| Status bit | Meaning when set |
|---:|---|
| 7 | ready |
| 6 | erase suspended |
| 5 | erase error |
| 4 | program error |
| 3 | programming voltage low |
| 2 | program suspended |
| 1 | block locked |

Bits 5 and 4 together report a wrong command sequence.

[COMMUNITY-RE] Firmware for virtual machines tells flash from RAM and ROM by writing `0x50` (Clear Status Register, leaving the device in Read Array mode) followed by `0x70` (Read Status Register) and reading back `0x00`. This machine therefore clears bit 7 as well on `0x50`, which a physical chip does not; reads immediately after `0x50` still return array data until `0x70` selects status mode.

### 1.4 CFI query fields

Offsets in units of the device's width:

| Offset | Field |
|---:|---|
| `0x10` | `"QRY"` |
| `0x13` | primary command set, 16 bits |
| `0x15` | address of the primary extended table, 16 bits |
| `0x1B`, `0x1C` | lowest and highest supply voltage: volts in bits 7:4, tenths in 3:0 |
| `0x1F`, `0x20` | typical time of a word and a buffer program, 2^n µs |
| `0x21`, `0x22` | typical time of a block and a chip erase, 2^n ms |
| `0x23..=0x26` | longest times for the same four, 2^n times the typical |
| `0x27` | device size, 2^n bytes |
| `0x28` | interface, 16 bits |
| `0x2A` | program buffer size, 2^n bytes, 16 bits |
| `0x2C` | number of erase regions |
| `0x2D` | first region: blocks − 1, 16 bits |
| `0x2F` | first region: block size / 256, 16 bits |

The primary extended table starts with `"PRI"` and its version as two ASCII digits.

---

## 2. Q35 host bridge and ICH9

### 2.1 Functions

| Function | ID | Class | Role |
|---|---|---|---|
| `00:00.0` | `8086:29C0` | `06_00_00` | Q35 memory controller, host bridge |
| `00:1f.0` | `8086:2918` | `06_01_00` | ICH9 LPC bridge |

A physical ICH9 also has PCI Express root ports at `00:1c.x`, SATA at `00:1f.2` and SMBus at `00:1f.3`. This machine has none of them. Its other functions are integrated endpoints on bus 0.

### 2.2 `PCIEXBAR`, host bridge offset `0x60`, 64 bits

| Bits | Field |
|---|---|
| 0 | window enabled |
| 2:1 | window length: `0` 256 MiB (256 buses), `1` 128 MiB, `2` 64 MiB, `3` reserved |
| 35:28 | window base for 256 MiB; bits 27 and 26 join it for the shorter lengths |

The dwords are at `0x60` and `0x64`. A function's configuration space starts at `base + (bus << 20 | device << 15 | function << 12)`, 4 KiB each. Configuration mechanism #1 at `0xCF8`/`0xCFC` reaches the first 256 bytes.

This machine supports only the 256 MiB length. It refuses a base that would put the window over RAM, the board, an enabled BAR or the framebuffer's RAM slot.

### 2.3 LPC bridge power management

| Offset | Bits | Field |
|---:|---|---|
| `0x40` | 15:7 | `PMBASE`, base of 128 bytes of ports |
| `0x40` | 0 | reads 1: I/O space |
| `0x44` | 7 | `ACPI_CNTL`: ports enabled |
| `0x44` | 2:0 | SCI interrupt selection |

| Port | Size | Register |
|---:|---:|---|
| `PMBASE + 0` | 2 | PM1 status |
| `PMBASE + 2` | 2 | PM1 enable |
| `PMBASE + 4` | 4 | PM1 control |
| `PMBASE + 8` | 4 | PM timer, 3.579545 MHz |

Port `0xCF9` is the reset control register.

---

## 3. Firmware configuration device (`fw_cfg`)

### 3.1 Ports on x86

| Port | Size | Access | Role |
|---:|---:|---|---|
| `0x510` | 2 | W | selector; also rewinds the item |
| `0x511` | 1 | R | next byte of the item; zeros past its end |
| `0x514` | 4 `be` | W | DMA record address, bits 63:32 |
| `0x518` | 4 `be` | W | DMA record address, bits 31:0; starts the transfer |

The data port overlaps the selector's second byte and is told apart by access size. The eight DMA register bytes, `0x514..=0x51B`, read as ASCII `QEMU CFG`.

### 3.2 Selectors

| Key | Item |
|---:|---|
| `0x0000` | signature, ASCII `QEMU` |
| `0x0001` | interface bits, 32 bits: bit 0 selector and data ports, bit 1 DMA |
| `0x0002` | system UUID, 16 bytes |
| `0x0003` | RAM size in bytes, 64 bits |
| `0x0005` | processors present at start, 16 bits |
| `0x000F` | highest number of processors, 16 bits |
| `0x0019` | file directory |
| `0x0020` and up | files |

Bit 15 of a key selects architecture-specific items.

### 3.3 File directory

A 32-bit `be` count, then one 64-byte entry per file:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 4 `be` | file size |
| 4 | 2 `be` | selector |
| 6 | 2 | reserved |
| 8 | 56 | NUL-terminated ASCII name |

### 3.4 DMA record

| Offset | Size | Field |
|---:|---:|---|
| 0 | 4 `be` | control |
| 4 | 4 `be` | length |
| 8 | 8 `be` | guest-physical buffer address |

| Control bits | Meaning |
|---|---|
| 0 | error, set by the device |
| 1 | read the item into the buffer |
| 2 | skip `length` bytes |
| 3 | select the item in bits 31:16 first |
| 4 | write the buffer into the item |
| 31:16 | selector |

The device writes control back when it is done: zero for success, bit 0 for an error. No item of this machine can be written, so bit 4 always fails.

### 3.5 File names

| Name | Contents |
|---|---|
| `etc/e820` | memory map, section 3.6 |
| `etc/acpi/rsdp` | ACPI root pointer |
| `etc/acpi/tables` | all other ACPI tables, end to end |
| `etc/table-loader` | commands that place and link the two, section 3.7 |
| `etc/smbios/smbios-anchor` | SMBIOS entry point |
| `etc/smbios/smbios-tables` | SMBIOS structures |

### 3.6 Memory map entry, 20 bytes without padding

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | start |
| 8 | 8 | length |
| 16 | 4 | type: 1 RAM, 2 reserved, 3 ACPI reclaimable, 4 ACPI NVS, 5 unusable |

### 3.7 Table loader command, 128 bytes

A 32-bit code, then the fields below without padding, then zeros. File names take 56 bytes, NUL-padded. Integers are little-endian.

| Code | Command | Fields |
|---:|---|---|
| 1 | allocate | file, alignment (4), zone (1): `1` anywhere below 4 GiB, `2` the segment at `0xF_0000` |
| 2 | add pointer | file to change, file pointed to, offset (4), pointer size (1) |
| 3 | add checksum | file, checksum offset (4), start (4), length (4) |

"Add pointer" adds the address at which the second file was placed to the value already at the offset. Such a value starts out as an offset into the second file. "Add checksum" makes the bytes of the range sum to zero modulo 256.

---

## 4. Plain display adapter (Bochs VBE / DISPI)

### 4.1 PCI identity

| Field | Value |
|---|---|
| ID | `1234:1111` |
| Class | `03_00_00` with VGA registers, `03_80_00` without |
| BAR0 | linear framebuffer, memory |
| BAR2 | registers, memory, 4 KiB (optional) |

### 4.2 Register access

| Path | Address |
|---|---|
| Index port | `0x01CE`, 16 bits |
| Data port | `0x01CF`, 16 bits; `0x01D0` for drivers that keep to aligned ports |
| MMIO | BAR2 + `0x500` + 2 × index, 16 bits |

This machine has the ports and BAR0 only. It reports class `03_00_00`, which firmware drivers look for, but has no VGA registers.

### 4.3 Registers

| Index | Register |
|---:|---|
| 0 | ID: `0xB0C0..=0xB0C5` |
| 1 | width in pixels |
| 2 | height in lines |
| 3 | bits per pixel |
| 4 | enable, below |
| 5 | bank |
| 6 | virtual width: pixels from one line to the next |
| 7 | virtual height |
| 8 | first visible column |
| 9 | first visible line |
| 10 | video memory in units of 64 KiB |

| Enable bit | Meaning |
|---:|---|
| 0 | display on |
| 1 | registers 1 to 3 read as their maxima |
| 5 | 8-bit palette entries |
| 6 | linear framebuffer |
| 7 | keep the memory's contents on a mode set |

In 32 bits per pixel a pixel is the bytes blue, green, red, unused.

---

## 5. SMBIOS 3.0

### 5.1 64-bit entry point, 24 bytes

| Offset | Size | Field |
|---:|---:|---|
| `0x00` | 5 | `"_SM3_"` |
| `0x05` | 1 | checksum: all bytes sum to zero modulo 256 |
| `0x06` | 1 | length, `0x18` |
| `0x07` | 3 | major version, minor version, document revision |
| `0x0A` | 1 | entry point revision, `1` |
| `0x0B` | 1 | reserved |
| `0x0C` | 4 | largest size of the structure table |
| `0x10` | 8 | address of the structure table |

### 5.2 Structures

Each starts with type (1), length of the fixed part (1) and handle (2). NUL-terminated strings follow the fixed part, and one more NUL ends the set; without strings there are two NULs. Fields refer to strings by number from 1, and 0 means none.

| Type | Structure | Fields, by offset |
|---:|---|---|
| 0 | firmware | vendor `0x04`, version `0x05`, start segment `0x06`, date `0x08`, ROM size `0x09`, characteristics `0x0A` |
| 1 | system | manufacturer `0x04`, product `0x05`, version `0x06`, serial `0x07`, UUID `0x08`, wake-up `0x18`, SKU `0x19`, family `0x1A` |
| 3 | enclosure | manufacturer `0x04`, type `0x05`, version `0x06`, serial `0x07` |
| 4 | processor | socket `0x04`, type `0x05`, family `0x06`, manufacturer `0x07`, ID `0x08`, version `0x10`, cores `0x23`, enabled `0x24`, threads `0x25` |
| 16 | memory array | location `0x04`, use `0x05`, error correction `0x06`, capacity in KiB `0x07`, devices `0x0D`, extended capacity in bytes `0x0F` |
| 17 | memory device | array `0x04`, widths `0x08` and `0x0A`, size `0x0C`, form factor `0x0E`, locator `0x10`, type `0x12`, extended size in MiB `0x1C` |
| 19 | mapped address of an array | start and end in KiB `0x04` and `0x08`, array `0x0C`, extended start and end in bytes `0x0F` and `0x17` |
| 32 | boot information | status `0x0A` |
| 127 | end of table | |

The first three UUID fields are little-endian.

This machine supplies types 1, 3 and 127. The firmware adds type 0. Types 4, 16, 17, 19 and 32 are listed for reference; processors and memory are described by ACPI and the memory map.

---

## 6. CMOS clock and memory size

Port `0x70` takes the register index in bits 6:0, and bit 7 masks NMI on a PC. Port `0x71` is the data. Registers `0x00..=0x0D` are the MC146818 clock and status registers.

The memory size registers are a PC firmware convention, not part of the clock chip:

| Registers | Value |
|---|---|
| `0x34`, `0x35` | RAM from 16 MiB up to the hole below 4 GiB, in units of 64 KiB, low byte first |
| `0x5B`, `0x5C`, `0x5D` | RAM from 4 GiB up, in units of 64 KiB, low byte first |

The 24-bit count ends 64 KiB short of 1 TiB. This machine shows `0xFF_FFFF` for anything larger; the memory map has the true size.

---

## Open Unknowns & Active RE Frontier

- [PROVISIONAL] These facts agree with the implementation and its unit tests in `os/vmm`. This revision records no firmware or Windows boot on hardware.
- [UNKNOWN] Which of the SMBIOS types this machine leaves out are missed by guest software. An inventory query inside a running guest would settle it.

## Revision Log

- 2026-12-30 · r1 · Initial facts for the reset vector and flash, Q35 and ICH9, `fw_cfg`, DISPI, SMBIOS and CMOS memory size. Written after the first implementation.
