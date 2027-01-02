---
doc_id: vmm.virtio-gpu-pci
platform: vmm
last_verified: 2026-12-13
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "OASIS VirtIO 1.2/1.3+ (virtio-spec bb1dd2e), PCIe MSI-X Base Specification, and Linux virtio-gpu UAPI, 2026-12-13"
applies_to: "MakepadOS VMM (x86-64 AMD SVM / Intel VMX and ARM64 EL2) paravirtualized GPU for Linux microVMs (virtio-gpu + Venus)"
---

# VirtIO-GPU over Modern PCI Transport (`virtio-gpu-pci`)

Clean-room Stage-A hardware and wire-protocol specification for exposing an isolated, paravirtualized `virtio-gpu` PCI device from the MakepadOS hypervisor to unmodified upstream Linux guests running the standard `virtio_gpu` DRM driver and Mesa `venus` Vulkan ICD.

All multi-byte integer fields in PCI configuration space, VirtIO transport structures, split virtqueues, and GPU control/cursor messages are **little-endian** (`le16`, `le32`, `le64`) unless explicitly noted as raw byte arrays (`u8[N]`). All reserved and padding bytes are written as `0` by conforming senders and ignored (or validated as `0` where noted) by receivers.

---

## 1. Modern VirtIO PCI Transport

MakepadOS exposes `virtio-gpu` exclusively as a **non-transitional (modern) VirtIO 1.0+ PCI device**. Legacy BAR0 I/O-space transport and VGA compatibility mode are not exposed.

### 1.1 PCI Type 0 Configuration Header (`0x00..=0x3F`)

Standard PCI Type 0 endpoint header layout (`os/vmm/src/pci.rs` ECAM window at `0xB000_0000`, plus legacy `0xCF8`/`0xCFC` mechanism #1):

| Offset | Size | Access | Field | Required Value / Semantics |
|---|---:|---|---|---|
| `0x00` | 2 | RO | Vendor ID | `0x1AF4` (mandatory VirtIO PCI Vendor ID). |
| `0x02` | 2 | RO | Device ID | `0x1050` (`0x1040 + 16`; VirtIO Device ID `16` = GPU). GPU has **no** transitional PCI ID in `0x1000..=0x103F`. |
| `0x04` | 2 | RW | Command | Bit 0: I/O Space (hardwire `0`). Bit 1 (`0x0002`): Memory Space Enable (must be `1` to decode BAR MMIO/SHM). Bit 2 (`0x0004`): Bus Master Enable (must be `1` before virtqueue DMA or MSI-X delivery). Bit 10 (`0x0400`): Interrupt Disable (masks legacy `INT#x` only; does not mask MSI-X). |
| `0x06` | 2 | RO | Status | Bit 3 (`0x0008`): Interrupt Status (when MSI-X is disabled, equals logical OR of all `ISR status` bits). Bit 4 (`0x0010`): Capabilities List — MUST be `1`. |
| `0x08` | 1 | RO | Revision ID | `>= 0x01` (recommended `0x01`; `0x00` is reserved for transitional/legacy matching). |
| `0x09` | 1 | RO | Prog IF | `0x00`. |
| `0x0A` | 1 | RO | Subclass | `0x80` (`DISPLAY_OTHER` — non-VGA display controller). |
| `0x0B` | 1 | RO | Base Class | `0x03` (`Display Controller`). Combined 24-bit class code is `0x038000` (DWORD at `0x08` = `0x0380_0001`). Class `0x030000` (`DISPLAY_VGA`) is only valid when VGA BAR0 framebuffer + VGA ports are emulated. |
| `0x0C` | 1 | RO | Cache Line Size | `0x00`. |
| `0x0D` | 1 | RO | Latency Timer | `0x00`. |
| `0x0E` | 1 | RO | Header Type | `0x00` (Type 0 endpoint, single-function). |
| `0x0F` | 1 | RO | BIST | `0x00`. |
| `0x10..=0x27` | 24 | RW | BAR0..BAR5 | Six 32-bit slots forming up to three 64-bit Memory BAR pairs (BAR0/1, BAR2/3, BAR4/5). See §1.2. |
| `0x28` | 4 | RO | CardBus CIS | `0x0000_0000`. |
| `0x2C` | 2 | RO | Subsystem Vendor ID | `0x1AF4` (informational). |
| `0x2E` | 2 | RO | Subsystem Device ID | `>= 0x0040` (recommended `0x1100`; non-transitional devices SHOULD use `>= 0x0040` so legacy drivers never match). |
| `0x30` | 4 | RO | Expansion ROM BAR | `0x0000_0000`. |
| `0x34` | 1 | RO | Capabilities Pointer | Byte offset of first capability in `0x40..=0xFC` (4-byte aligned; e.g., `0x40`). |
| `0x35..=0x3B` | 7 | RO | Reserved | `0`. |
| `0x3C` | 1 | RW | Interrupt Line | OS scratch register (reset `0x00`). |
| `0x3D` | 1 | RO | Interrupt Pin | `0x01` (`INTA#`) if legacy `INT#x` fallback is wired; `0x00` if strictly MSI-X-only. |
| `0x3E..=0x3F` | 2 | RO | Min_Gnt / Max_Lat | `0x0000`. |

### 1.2 64-Bit BAR Encoding, Sizing, and MakepadOS BAR Allocation

Each 64-bit Memory BAR occupies two consecutive 32-bit BAR registers: low dword at `0x10 + 4 * n` and high dword at `0x10 + 4 * (n + 1)` where `n ∈ {0, 2, 4}`. VirtIO PCI capabilities reference a 64-bit BAR pair by its **lower BAR index** (`bar ∈ {0, 2, 4}`).

Low-4-bit read-only type attributes of a 64-bit Memory BAR low dword:
- Bit `0`: `0` (Memory Space Indicator).
- Bits `[2:1]`: `0b10` (`0x4`, 64-bit address space; `0b00` denotes 32-bit).
- Bit `3`: `0` (non-prefetchable) or `1` (`0x8`, prefetchable).
- Combined low-4-bit masks: `0x4` = 64-bit non-prefetchable; `0xC` = 64-bit prefetchable.

**BAR sizing protocol (PCI standard):**
- Each implemented BAR has a power-of-two byte size `S >= 4096` (`0x1000`).
- When the guest writes `0xFFFF_FFFF` to the low and high BAR dwords (typically with Command `MEM_SPACE` disabled), the device latches the size mask:
  - Low dword reads back `((!(S - 1)) as u32 & !0xF) | type_flags`.
  - High dword reads back `((!(S - 1)) >> 32) as u32`.
- Writing a normal base address clears the low bits below `S` (`base & !(S - 1)`) and preserves `type_flags` in bits `[3:0]`. Unimplemented BARs hardwire all bits to `0`.

**Recommended MakepadOS BAR Map** `[PROVISIONAL]`:

| BAR Pair | `cap.bar` | Type Flags | Size | Guest Placement | Contents |
|---|---:|---|---:|---|---|
| BAR0/1 | `0` | `0x4` (64-bit, non-prefetchable) | 16 KiB (`0x4000`) | 32-bit PCI MMIO hole | Page 0 (`0x0000`): `COMMON_CFG`; Page 1 (`0x1000`): `ISR_CFG`; Page 2 (`0x2000`): `DEVICE_CFG`; Page 3 (`0x3000`): `NOTIFY_CFG`. |
| BAR2/3 | `2` | `0x4` (64-bit, non-prefetchable) | 8 KiB (`0x2000`) | 32-bit PCI MMIO hole | Page 0 (`0x0000`): MSI-X Table; Page 1 (`0x1000`): MSI-X PBA (4 KiB page separation per PCIe MSI-X rules). |
| BAR4/5 | `4` | `0xC` (64-bit, prefetchable) | Power-of-2, e.g., 256 MiB..4 GiB | 64-bit PCI MMIO aperture above high RAM | `VIRTIO_GPU_SHM_ID_HOST_VISIBLE` (`shmid = 1`) aperture for `RESOURCE_MAP_BLOB` / `RESOURCE_UNMAP_BLOB`. |

Separating every VirtIO register region and the MSI-X Table/PBA onto distinct 4 KiB pages lets Linux `ioremap` each region cleanly and allows simple page-index dispatch on MMIO exits.

### 1.3 VirtIO Structure PCI Capabilities (`cap_vndr = 0x09`)

Every VirtIO transport structure is advertised as a vendor-specific PCI capability (`cap_vndr = 0x09`) in the PCI capability linked list (`0x40..=0xFC`). All fields are read-only except inside `VIRTIO_PCI_CAP_PCI_CFG`.

**Base capability header (`virtio_pci_cap`, 16 bytes):**

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `+0x00` | 1 | `u8` | `cap_vndr` | `0x09` (`PCI_CAP_ID_VNDR`). |
| `+0x01` | 1 | `u8` | `cap_next` | Config-space offset of next capability (`0x00` terminates list). |
| `+0x02` | 1 | `u8` | `cap_len` | Total byte length of this capability including extended trailing fields. |
| `+0x03` | 1 | `u8` | `cfg_type` | Structure type discriminator (see table below). |
| `+0x04` | 1 | `u8` | `bar` | BAR index (`0..=5`; reserved values ignored by driver). |
| `+0x05` | 1 | `u8` | `id` | Region identifier (for `SHARED_MEMORY_CFG`: unique `shmid`; undefined for single-instance types). |
| `+0x06` | 2 | `u8[2]` | `padding` | `0x00, 0x00`. |
| `+0x08` | 4 | `le32` | `offset` | Byte offset within `bar` (low 32 bits). |
| `+0x0C` | 4 | `le32` | `length` | Byte length of structure (low 32 bits). |

**Capability types (`cfg_type`):**

| `cfg_type` | Name | `cap_len` | Extended Fields After `+0x0F` | Alignment & Mandatory Rules |
|---:|---|---:|---|---|
| `1` | `VIRTIO_PCI_CAP_COMMON_CFG` | 16 | None | **Mandatory.** `offset` MUST be 4-byte aligned. `length >= 0x38` (56B for VirtIO 1.0/1.1; `0x40` for 1.3). |
| `2` | `VIRTIO_PCI_CAP_NOTIFY_CFG` | 20 | `+0x10`: `le32 notify_off_multiplier` | **Mandatory.** `offset` 2-byte aligned (4-byte if `VIRTIO_F_NOTIFICATION_DATA`). Multiplier is `0` or power-of-2 (and multiple of 4 if `VIRTIO_F_NOTIFICATION_DATA`). `length >= max_queue_notify_off * multiplier + 2` (or `+ 4`). |
| `3` | `VIRTIO_PCI_CAP_ISR_CFG` | 16 | None | **Mandatory.** No offset alignment requirement. `length >= 1`. |
| `4` | `VIRTIO_PCI_CAP_DEVICE_CFG` | 16 | None | **Mandatory for GPU.** `offset` MUST be 4-byte aligned. `length >= 16` (`>= 20` if `VIRTIO_GPU_F_BLOB_ALIGNMENT` offered). |
| `5` | `VIRTIO_PCI_CAP_PCI_CFG` | 20 | `+0x10`: `u8 pci_cfg_data[4]` | **Mandatory per VirtIO PCI spec.** Fallback config-space access window; `bar`, `offset`, `length` (1/2/4), and `pci_cfg_data` are RW. |
| `8` | `VIRTIO_PCI_CAP_SHARED_MEMORY_CFG` | 24 | `+0x10`: `le32 offset_hi`<br>`+0x14`: `le32 length_hi` | **Required for host-visible blobs.** Uses 64-bit `virtio_pci_cap64`. `cap.id` MUST be unique per device. |
| `9` | `VIRTIO_PCI_CAP_VENDOR_CFG` | `>= 8` | `+0x04`: `le16 vendor_id` (`!= 0x1AF4`) + vendor bytes | Optional debug/vendor data; total length multiple of 4; reads MUST have no side effects. |

**64-bit Shared Memory Capability (`VIRTIO_PCI_CAP_SHARED_MEMORY_CFG`, 24 bytes):**
- Full 64-bit BAR-relative offset: `full_offset = (u64::from(offset_hi) << 32) | u64::from(offset)`.
- Full 64-bit region length: `full_length = (u64::from(length_hi) << 32) | u64::from(length)`.
- Invariant: `[full_offset, full_offset + full_length)` MUST be completely contained within the BAR identified by `cap.bar`.
- **Critical `shmid` (`cap.id`) values for VirtIO-GPU:**

| `cap.id` (`shmid`) | Name | Meaning |
|---:|---|---|
| `0` | `VIRTIO_GPU_SHM_ID_UNDEFINED` | Undefined / invalid — MUST **NOT** be used for the host-visible blob aperture. |
| `1` | `VIRTIO_GPU_SHM_ID_HOST_VISIBLE` | Host-visible shared memory region for `VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB` and `VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB`. |

> **Implementation note:** Both the OASIS VirtIO GPU specification and Linux `virtgpu_kms.c` query `shmid = 1` (`VIRTIO_GPU_SHM_ID_HOST_VISIBLE`), **not** `0`. Setting `cap.id = 0` causes Linux to ignore the SHM BAR and disable host-visible blob mappings.

**`VIRTIO_PCI_CAP_PCI_CFG` fallback access semantics:**
- Guest writes target `bar`, access width `length ∈ {1, 2, 4}`, and aligned `offset` (`offset % length == 0`) inside the capability header.
- Reading `pci_cfg_data` performs a `length`-byte read at `(bar, offset)` and returns those bytes in the low `length` bytes of `pci_cfg_data`.
- Writing `pci_cfg_data` performs a `length`-byte write to `(bar, offset)` using the low `length` bytes of `pci_cfg_data`.
- The device MUST validate that `(bar, offset, length)` falls inside a BAR range advertised by another VirtIO capability (`COMMON_CFG`, `NOTIFY_CFG`, `ISR_CFG`, or `DEVICE_CFG`) and reject out-of-range or unaligned accesses safely (read `0`, drop write).

### 1.4 Common Configuration Structure (`VIRTIO_PCI_CAP_COMMON_CFG`)

Located at `(cap.bar, cap.offset)` from the `COMMON_CFG` capability. Drivers MUST use 8-bit accesses for 8-bit fields, aligned 16-bit accesses for 16-bit fields, and aligned 32-bit accesses for 32-bit and 64-bit fields. **For all 64-bit fields (`queue_desc`, `queue_driver`, `queue_device`), the device MUST support independent 32-bit reads and writes to the low dword (`+0`) and high dword (`+4`), as well as 64-bit aligned accesses.**

| Offset | Size | Type | Access | Field | Reset Value / Behavior |
|---|---:|---|---|---|---|
| `0x00` | 4 | `le32` | RW | `device_feature_select` | `0`. Selects 32-bit bank `sel` (bits `32*sel ..= 32*sel+31`) exposed in `device_feature`. |
| `0x04` | 4 | `le32` | RO | `device_feature` | Offered feature bits for `device_feature_select` (`0` for `sel >= 2` when no bits >= 64 exist). |
| `0x08` | 4 | `le32` | RW | `driver_feature_select` | `0`. Selects 32-bit bank `sel` for `driver_feature`. |
| `0x0C` | 4 | `le32` | RW | `driver_feature` | Driver-accepted feature bits for `driver_feature_select`. |
| `0x10` | 2 | `le16` | RW | `config_msix_vector` | `0xFFFF` (`VIRTIO_MSI_NO_VECTOR`). Maps config-change IRQs to MSI-X table index `0..N-1` (or `0xFFFF` to disable). |
| `0x12` | 2 | `le16` | RO | `num_queues` | `2` (`controlq` = 0, `cursorq` = 1). Excludes admin queues. |
| `0x14` | 1 | `u8` | RW | `device_status` | `0x00`. Writing `0` resets the device synchronously and returns `0` once reset completes. |
| `0x15` | 1 | `u8` | RO | `config_generation` | `0x00`. Incremented modulo 256 whenever device-specific config changes after prior driver read. |
| `0x16` | 2 | `le16` | RW | `queue_select` | `0`. Selects which virtqueue (`0` or `1`) the registers at `0x18..=0x3B` address. |
| `0x18` | 2 | `le16` | RW | `queue_size` | Max supported ring size for selected queue (power of 2, e.g., `256` or `1024`), or `0` if `queue_select >= num_queues`. Driver may write a smaller power-of-2 value before `queue_enable`. |
| `0x1A` | 2 | `le16` | RW | `queue_msix_vector` | `0xFFFF` (`VIRTIO_MSI_NO_VECTOR`). Maps selected queue's used-buffer IRQs to MSI-X vector `0..N-1`. |
| `0x1C` | 2 | `le16` | RW | `queue_enable` | `0`. Driver writes `1` after configuring queue fields; driver MUST NOT write `0`. |
| `0x1E` | 2 | `le16` | RO | `queue_notify_off` | Multiplier index for selected queue (recommended: equals queue index `0` for `controlq`, `1` for `cursorq`). |
| `0x20` | 8 | `le64` | RW | `queue_desc` | `0`. GPA of Descriptor Area (`0x20` low, `0x24` high). Writable only while `queue_enable == 0`. |
| `0x28` | 8 | `le64` | RW | `queue_driver` | `0`. GPA of Driver/Available Area (`0x28` low, `0x2C` high). Writable only while `queue_enable == 0`. |
| `0x30` | 8 | `le64` | RW | `queue_device` | `0`. GPA of Device/Used Area (`0x30` low, `0x34` high). Writable only while `queue_enable == 0`. |
| `0x38` | 2 | `le16` | RO | `queue_notif_config_data` | Valid only if `VIRTIO_F_NOTIF_CONFIG_DATA` (bit 39) negotiated; `0` otherwise. |
| `0x3A` | 2 | `le16` | RW | `queue_reset` | Valid only if `VIRTIO_F_RING_RESET` (bit 40) negotiated. Writing `1` resets selected queue; reads `0` when reset finishes (also clears `queue_enable`). |
| `0x3C` | 2 | `le16` | RO | `admin_queue_index` | Valid only if `VIRTIO_F_ADMIN_VQ` (bit 41) negotiated; `0` otherwise. |
| `0x3E` | 2 | `le16` | RO | `admin_queue_num` | Valid only if `VIRTIO_F_ADMIN_VQ` (bit 41) negotiated; `0` otherwise. |

### 1.5 Queue Notification (Doorbell) & ISR Status

**Queue Notification (`VIRTIO_PCI_CAP_NOTIFY_CFG`):**
- Doorbell byte offset within `notify_cap.bar` for queue `q`:
  `doorbell_off(q) = notify_cap.offset + u64::from(queue_notify_off(q)) * u64::from(notify_off_multiplier)`
- Recommended MakepadOS setting: `notify_off_multiplier = 4` (or `0` for a single shared doorbell), `queue_notify_off(0) = 0`, `queue_notify_off(1) = 1`.
- When `VIRTIO_F_NOTIFICATION_DATA` (bit 38) is **not** negotiated: driver performs a **16-bit** write containing the queue index (`0` or `1`) to `doorbell_off(q)`.
- When `VIRTIO_F_NOTIFICATION_DATA` **is** negotiated: driver performs a **32-bit** write (`[15:0]` = queue index or `queue_notif_config_data`, `[30:16]` = next available ring index for split queues, `[31]` = reserved `0`).

**ISR Status (`VIRTIO_PCI_CAP_ISR_CFG`):**
- Single 8-bit read-only register at `(isr_cap.bar, isr_cap.offset)`:
  - Bit `0` (`0x01`): Queue Interrupt (used buffer posted on any virtqueue).
  - Bit `1` (`0x02`): Device Configuration Interrupt (config space changed or `DEVICE_NEEDS_RESET` asserted).
  - Bits `[7:2]`: Reserved (`0`).
- **Read-to-clear side effect:** Reading this byte atomically returns the latched bitmask, clears the register to `0x00`, clears PCI Status bit 3, and deasserts `INT#x`.
- When MSI-X is enabled, the device delivers MSI-X messages instead of asserting `INT#x`, and the driver does not poll ISR Status for queue interrupts.

### 1.6 PCI MSI-X Capability (`cap_id = 0x11`) & Vector Routing

**PCI MSI-X Capability Structure (12 bytes in PCI configuration space):**

| Offset | Size | Type | Access | Field | Bit Layout / Value |
|---|---:|---|---|---|---|
| `+0x00` | 1 | `u8` | RO | Capability ID | `0x11` (`PCI_CAP_ID_MSIX`). |
| `+0x01` | 1 | `u8` | RO | Next Pointer | Next capability offset or `0x00`. |
| `+0x02` | 2 | `le16` | RW/RO | Message Control | Bits `[10:0]` (RO): `Table Size = N - 1` (`0..=0x7FF`; recommended `2` for `N = 3` vectors: 0=config, 1=`controlq`, 2=`cursorq`). Bits `[13:11]`: Reserved (`0`). Bit `14` (RW): `Function Mask` (masks all vectors when `1`). Bit `15` (RW): `MSI-X Enable` (`1` enables MSI-X and disables `INT#x`). |
| `+0x04` | 4 | `le32` | RO | Table Offset / BIR | Bits `[2:0]`: `BIR` (e.g., `2` for BAR2/3). Bits `[31:3]`: 8-byte-aligned byte offset within BAR (`raw & !0x7`; e.g., `0x0000`). |
| `+0x08` | 4 | `le32` | RO | PBA Offset / BIR | Bits `[2:0]`: `BIR` (e.g., `2` for BAR2/3). Bits `[31:3]`: 8-byte-aligned byte offset within BAR (`raw & !0x7`; e.g., `0x1000`). |

**MSI-X Table Entry (16 bytes per vector `v ∈ 0..N`, at `BAR[Table BIR] + Table Offset + 16 * v`):**

| Offset | Size | Type | Access | Field | Reset / Behavior |
|---|---:|---|---|---|---|
| `+0x00` | 4 | `le32` | RW | `msg_addr_lo` | `0`. Low 32 bits of MSI target address. |
| `+0x04` | 4 | `le32` | RW | `msg_addr_hi` | `0`. High 32 bits of MSI target address. |
| `+0x08` | 4 | `le32` | RW | `msg_data` | `0`. 32-bit MSI payload. |
| `+0x0C` | 4 | `le32` | RW | `vector_ctrl` | `0x0000_0001` (Bit 0 = **Masked** on reset!). Bits `[31:1]` reserved `0`. |

**Pending Bit Array (PBA, at `BAR[PBA BIR] + PBA Offset`):**
- Array of `ceil(N / 64)` read-only 64-bit QWORDs. Bit `v` is set to `1` if vector `v` fires while masked (`Function Mask == 1` or `vector_ctrl[0] == 1`). When unmasked while pending, the device fires vector `v` and clears bit `v`.

**VirtIO MSI-X mapping contract:**
- `VIRTIO_MSI_NO_VECTOR = 0xFFFF`.
- On device reset, `config_msix_vector` and every queue's `queue_msix_vector` reset to `0xFFFF`.
- Writing a valid index `v < N` maps that event source to MSI-X entry `v` and reads back `v`. Writing `0xFFFF` or an out-of-range index unmaps the event source and reads back `0xFFFF` (`VIRTIO_MSI_NO_VECTOR`).
- If MSI-X is enabled and an event source's mapped vector is `0xFFFF`, the device MUST NOT emit an interrupt for that source.
- Multiple event sources (e.g., config + `controlq`) MAY share the same MSI-X vector; the driver must check all sources mapped to that vector.

**x86-64 Local APIC MSI decoding (for `os/vmm/src/irqchip.rs` `ApicMessage` delivery):**
- `msg_addr_lo[31:20]` MUST equal `0xFEE` (`0xFEE0_0000` LAPIC MSI aperture).
- `msg_addr_lo[19:12]`: Destination APIC ID bits `[7:0]` (extended APIC ID bits `[31:8]` in `msg_addr_hi[31:8]` if x2APIC/remapping is advertised; otherwise `0`).
- `msg_addr_lo[3]`: Redirection Hint (`RH`).
- `msg_addr_lo[2]`: Destination Mode (`DM`: `0` = Physical, `1` = Logical).
- `msg_data[7:0]`: Interrupt Vector (`0x10..=0xFF`; vectors `< 0x10` are illegal per x86 LAPIC).
- `msg_data[10:8]`: Delivery Mode (`0b000` Fixed, `0b001` Lowest Priority, `0b100` NMI).
- `msg_data[14]`: Level (`0` Deassert, `1` Assert).
- `msg_data[15]`: Trigger Mode (`0` Edge — standard for MSI-X, `1` Level).

### 1.7 Device Status Negotiation State Machine

Bits of `common_cfg.device_status` (`0x14`):

| Bit | Value | Name | Owner | Meaning |
|---:|---:|---|---|---|
| — | `0x00` | `RESET` | Driver | Writing `0` triggers device reset; driver polls until read returns `0`. |
| `0` | `0x01` | `ACKNOWLEDGE` | Driver | OS discovered the PCI device. |
| `1` | `0x02` | `DRIVER` | Driver | OS bound a matching `virtio_gpu` driver. |
| `2` | `0x04` | `DRIVER_OK` | Driver | Driver setup complete; device is live and may process virtqueues. |
| `3` | `0x08` | `FEATURES_OK` | Driver/Device | Feature negotiation complete; device clears this bit if negotiated feature set is unacceptable. |
| `6` | `0x40` | `DEVICE_NEEDS_RESET` | Device | Unrecoverable device/queue fault; device stops touching guest memory and raises config IRQ. Cleared ONLY by writing `0`. |
| `7` | `0x80` | `FAILED` | Driver | Driver abandoned device initialization. |

**Mandatory initialization state sequence:**

```
RESET (0x00)
  -> write 0x01 (ACKNOWLEDGE)
  -> write 0x03 (ACKNOWLEDGE | DRIVER)
  -> read device_feature (sel = 0, 1, ...)
  -> write driver_feature (sel = 0, 1, ...)       [subset of offered bits]
  -> write 0x0B (ACKNOWLEDGE | DRIVER | FEATURES_OK)
  -> read device_status:
       - if bit 3 (FEATURES_OK) == 0 -> abort (write 0x80 FAILED)
       - device MUST reject (clear FEATURES_OK) if:
           * VIRTIO_F_VERSION_1 (bit 32) is NOT accepted, OR
           * any unoffered bit is set, OR
           * VIRTIO_GPU_F_CONTEXT_INIT (4) is set without VIRTIO_GPU_F_VIRGL (0), OR
           * VIRTIO_GPU_F_BLOB_ALIGNMENT (5) is set without VIRTIO_GPU_F_RESOURCE_BLOB (3)
  -> configure MSI-X (config_msix_vector, queue_msix_vector)
  -> configure queues 0 and 1 (queue_select, queue_size, queue_desc/driver/device, queue_enable = 1)
  -> write 0x0F (ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK)
  -> LIVE (device processes doorbells and returns used buffers)
```

Invariants:
- Once `FEATURES_OK` is set, the driver MUST NOT modify `driver_feature`; the device ignores subsequent feature writes.
- The device MUST NOT read descriptor rings or process buffers until `DRIVER_OK` is set and `DEVICE_NEEDS_RESET` is clear.
- Writing `0x00` to `device_status` from any state MUST immediately quiesce all queues, cancel/drain pending GPU fences, unmap every SHM blob with full EPT/NPT TLB shootdown, destroy all contexts/resources/scanouts, clear `ISR status` and `events_read`, reset all queue states and MSI-X vector mappings to `0xFFFF`, and present `0x00` in `device_status`.

---

## 2. Feature Bits & Device Configuration Space

### 2.1 VirtIO-GPU Device Feature Bits (`0..=23`)

| Bit | Name | Dependencies | Semantics | MakepadOS Venus Profile |
|---:|---|---|---|---|
| `0` | `VIRTIO_GPU_F_VIRGL` | None | Enables 3D commands (`0x0200..=0x0207`), rendering contexts, capsets, and `HOST3D`/`HOST3D_GUEST` blobs. | **Offer (Required)** |
| `1` | `VIRTIO_GPU_F_EDID` | None | Enables `VIRTIO_GPU_CMD_GET_EDID` (`0x010A`). | **Offer (Recommended)** |
| `2` | `VIRTIO_GPU_F_RESOURCE_UUID` | None | Enables `VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID` (`0x010B`) for cross-virtio export. | Optional (`0` initially) |
| `3` | `VIRTIO_GPU_F_RESOURCE_BLOB` | None | Enables `RESOURCE_CREATE_BLOB`, `SET_SCANOUT_BLOB`, and (when `SHM_ID_HOST_VISIBLE` is advertised) `RESOURCE_MAP_BLOB` / `RESOURCE_UNMAP_BLOB`. | **Offer (Required)** |
| `4` | `VIRTIO_GPU_F_CONTEXT_INIT` | Requires bit `0` (`VIRGL`) | Enables `context_init` capset selection in `CTX_CREATE` and per-ring timelines (`VIRTIO_GPU_FLAG_INFO_RING_IDX`, `ring_idx ∈ 0..=63`). | **Offer (Required)** |
| `5` | `VIRTIO_GPU_F_BLOB_ALIGNMENT` | Requires bit `3` (`RESOURCE_BLOB`) | Exposes `blob_alignment` at `virtio_gpu_config + 0x10`; enforces blob `size` and `offset` alignment (critical for 16 KiB ARM64 hosts with 4 KiB guests). | Offer when host page size > 4 KiB (or always with `4096`/`16384`) |

### 2.2 Core Transport-Independent Feature Bits (`24..=41`)

| Bit | Name | Semantics | MakepadOS Setting |
|---:|---|---|---|
| `24` | `VIRTIO_F_NOTIFY_ON_EMPTY` | Legacy only. | Do not offer (`0`). |
| `27` | `VIRTIO_F_ANY_LAYOUT` | Legacy only (implicit in VirtIO 1.0+). | Do not offer (`0`). |
| `28` | `VIRTIO_F_INDIRECT_DESC` | Indirect descriptor tables (`VIRTQ_DESC_F_INDIRECT = 4`). | Recommended (`1`) for large SG chains; optional if direct chains suffice. |
| `29` | `VIRTIO_F_EVENT_IDX` | `used_event` / `avail_event` notification suppression. | Optional (`0` initially, `1` for IRQ coalescing). |
| `32` | `VIRTIO_F_VERSION_1` | Modern VirtIO 1.0+ compliance (little-endian, PCI caps). | **Mandatory (`1`)**. |
| `33` | `VIRTIO_F_ACCESS_PLATFORM` | DMA addresses require platform/IOMMU translation. | `0` (no guest vIOMMU). |
| `34` | `VIRTIO_F_RING_PACKED` | Packed virtqueue format. | `0` (split virtqueues are baseline). |
| `35` | `VIRTIO_F_IN_ORDER` | Device completes descriptors strictly in submission order. | **MUST be `0`!** Venus completes commands out-of-order across independent `(ctx_id, ring_idx)` timelines and unfenced fast-paths. |
| `36` | `VIRTIO_F_ORDER_PLATFORM` | Hardware-strength platform memory barriers. | `0` (software VMM on coherent host). |
| `37` | `VIRTIO_F_SR_IOV` | PCI SR-IOV virtual functions. | `0`. |
| `38` | `VIRTIO_F_NOTIFICATION_DATA` | 32-bit doorbell carrying queue index + avail index. | `0`. |
| `39` | `VIRTIO_F_NOTIF_CONFIG_DATA` | Custom doorbell identifier in `queue_notif_config_data`. | `0`. |
| `40` | `VIRTIO_F_RING_RESET` | Per-queue reset via `common_cfg.queue_reset`. | `0`. |
| `41` | `VIRTIO_F_ADMIN_VQ` | Administration virtqueues. | `0`. |

### 2.3 Device Configuration Space (`virtio_gpu_config`)

Exposed via `VIRTIO_PCI_CAP_DEVICE_CFG` at a 4-byte-aligned BAR offset:

| Offset | Size | Type | Access | Field | Value / Rules |
|---|---:|---|---|---|---|
| `0x00` | 4 | `le32` | RO | `events_read` | Bitmask of pending GPU events. Bit `0` (`0x0000_0001`) = `VIRTIO_GPU_EVENT_DISPLAY` (display geometry/EDID changed). Driver MUST NOT write. |
| `0x04` | 4 | `le32` | WO / W1C | `events_clear` | Writing a `1` to bit `k` clears bit `k` in `events_read` (`events_read &= !val`). Unlike read-only VirtIO-MMIO config spaces, `virtio-gpu` **MUST** accept 32-bit writes at `0x04`. Reads return `0`. |
| `0x08` | 4 | `le32` | RO | `num_scanouts` | Maximum supported scanouts: **minimum `1`, maximum `16`** (`VIRTIO_GPU_MAX_SCANOUTS`). Even for headless Devhub Vulkan microVMs, MUST be `>= 1` (e.g., `1`, reporting disabled or virtual offscreen mode in `GET_DISPLAY_INFO`) so Linux `virtio_gpu` probe succeeds. |
| `0x0C` | 4 | `le32` | RO | `num_capsets` | Number of supported capsets (`>= 0`). For Venus-only MakepadOS microVMs: `1` (index `0` -> `VIRTIO_GPU_CAPSET_VENUS = 4`). |
| `0x10` | 4 | `le32` | RO | `blob_alignment` | Valid only when `VIRTIO_GPU_F_BLOB_ALIGNMENT` (bit 5) is negotiated. Power-of-two byte alignment required for blob `size` and `offset` (`1..=0x8000_0000` representable in `le32`; OASIS notes conceptual upper bound `2^32`). Set to host page size (`4096` on x86-64; `16384` on Apple Silicon). |

**Display change notification flow:** When host display topology changes, device sets bit 0 in `events_read`, increments `config_generation` (once per observable change), and fires the config interrupt (`config_msix_vector` if MSI-X enabled, else `ISR bit 1` + `INT#x`). The driver reads `events_read`, writes the observed bits to `events_clear`, and re-issues `GET_DISPLAY_INFO` (and `GET_EDID` if `VIRTIO_GPU_F_EDID` negotiated).

---

## 3. Virtqueues (`controlq` and `cursorq`)

### 3.1 Queue Assignments

| Queue Index | Name | Permitted Commands | Priority / Ordering |
|---:|---|---|---|
| `0` | `controlq` | All 2D (`0x0100..=0x010D`), 3D/context/blob (`0x0200..=0x0209`), and capset commands. | Asynchronous processing allowed; fenced commands complete in per-timeline order (may complete out-of-order across timelines). |
| `1` | `cursorq` | Cursor fast-track (`VIRTIO_GPU_CMD_UPDATE_CURSOR = 0x0300`, `VIRTIO_GPU_CMD_MOVE_CURSOR = 0x0301`). | Independent of `controlq` stalls; cursor resource must already be populated and fenced on `controlq` prior to cursor update. |

### 3.2 Split Virtqueue Memory Layouts (VirtIO 1.2 §2.7)

Let `Q` be the negotiated `queue_size` (power of 2, `1 <= Q <= 32768`; MakepadOS default max `256` or `1024`). Each of the three areas is physically contiguous in guest RAM:

| Area | Common Config Register | Min GPA Alignment | Total Byte Size |
|---|---|---:|---|
| Descriptor Table | `queue_desc` | 16 bytes | `16 * Q` |
| Available Ring | `queue_driver` | 2 bytes | `6 + 2 * Q` (4B header + `2 * Q` ring + 2B `used_event`) |
| Used Ring | `queue_device` | 4 bytes | `6 + 8 * Q` (4B header + `8 * Q` ring + 2B `avail_event`) |

**Descriptor Table Entry (16 bytes, `desc[i]` for `0 <= i < Q`):**

| Offset | Size | Type | Field | Semantics |
|---|---:|---|---|---|
| `+0x00` | 8 | `le64` | `addr` | Guest-physical address of buffer (or indirect descriptor table if `INDIRECT` set). |
| `+0x08` | 4 | `le32` | `len` | Byte length of buffer (multiple of 16 if `INDIRECT` set). |
| `+0x0C` | 2 | `le16` | `flags` | Bit 0 (`0x0001`): `VIRTQ_DESC_F_NEXT` (chains to `next`). Bit 1 (`0x0002`): `VIRTQ_DESC_F_WRITE` (`1` = device-writable, `0` = device-readable). Bit 2 (`0x0004`): `VIRTQ_DESC_F_INDIRECT` (only if `VIRTIO_F_INDIRECT_DESC` negotiated). |
| `+0x0E` | 2 | `le16` | `next` | Next descriptor index (`< Q`), valid iff `VIRTQ_DESC_F_NEXT` is set. |

**Available Ring (`avail` — driver writes, device reads):**
- `+0x00` (`le16`): `flags` — Bit 0 (`1`) = `VIRTQ_AVAIL_F_NO_INTERRUPT` (advisory suppression when `VIRTIO_F_EVENT_IDX` is NOT negotiated; ignored when `EVENT_IDX` IS negotiated).
- `+0x02` (`le16`): `idx` — free-running wrapping counter (mod 65536) of next slot driver will write. Pending entries = `avail.idx.wrapping_sub(last_avail_idx)`.
- `+0x04` (`le16[Q]`): `ring[slot]` — head descriptor index (`slot = k % Q`).
- `+4 + 2*Q` (`le16`): `used_event` — valid iff `VIRTIO_F_EVENT_IDX` negotiated; device notifies when used index passes `used_event` (i.e., old `used_idx` -> new `used_idx` crosses `used_event + 1` in mod-65536 arithmetic).

**Used Ring (`used` — device writes, driver reads):**
- `+0x00` (`le16`): `flags` — Bit 0 (`1`) = `VIRTQ_USED_F_NO_NOTIFY` (when `EVENT_IDX` NOT negotiated).
- `+0x02` (`le16`): `idx` — free-running wrapping counter (mod 65536); **device MUST write `ring[slot]` and all device-writable buffer bytes with Release ordering BEFORE updating `used.idx`**.
- `+0x04` (`8 * Q` bytes): `ring[slot]` entries, each 8 bytes:
  - `+0x00` (`le32`): `id` — head descriptor index from available ring.
  - `+0x04` (`le32`): `len` — total bytes written by device into device-writable descriptors.
- `+4 + 8*Q` (`le16`): `avail_event` — valid iff `VIRTIO_F_EVENT_IDX` negotiated.

**Indirect Descriptors (when `VIRTIO_F_INDIRECT_DESC` negotiated):**
- A main-ring descriptor with `VIRTQ_DESC_F_INDIRECT` (`4`) points to an array of `len / 16` descriptors at GPA `addr` (`len` MUST be nonzero and divisible by 16; `VIRTQ_DESC_F_WRITE` on the outer descriptor is ignored; `VIRTQ_DESC_F_NEXT` MUST NOT be set alongside `INDIRECT`).
- Traversal starts at indirect index `0`, follows `next` while `VIRTQ_DESC_F_NEXT` is set, MUST NOT contain nested `INDIRECT` flags, MUST stay within `len / 16` entries, and total chain length MUST NOT exceed queue size / configured cap (prevents cycles).

*(Note: Packed virtqueues under `VIRTIO_F_RING_PACKED` are not offered in the MakepadOS baseline; if added later, 16-byte `pvirtq_desc` entries use single-bit wrap counters via `AVAIL = 1 << 7` and `USED = 1 << 15`, with 4-byte Driver/Device Event Suppression areas.)*

### 3.3 Descriptor Chain Framing & Error Handling Rules

1. **Logical byte-stream framing (no descriptor boundary assumptions):**
   - Every chain consists of zero or more device-readable descriptors (`WRITE == 0`) followed strictly by zero or more device-writable descriptors (`WRITE == 1`). Any readable descriptor after a writable descriptor is a fatal queue error.
   - The device MUST concatenate all readable descriptors into a single logical request byte stream and all writable descriptors into a single logical response byte stream. Drivers (including Linux `virtgpu_vq.c`) frequently split header and trailing payload (`virtio_gpu_mem_entry[]` or `SUBMIT_3D` stream) across multiple readable descriptors.
2. **Writable buffer length & `cursorq` zero-writable fast path:**
   - Standard `controlq` commands supply a device-writable buffer of at least 24 bytes (or the full expected response struct size for `GET_DISPLAY_INFO`, `GET_EDID`, `GET_CAPSET_INFO`, `GET_CAPSET`, `RESOURCE_ASSIGN_UUID`, `RESOURCE_MAP_BLOB`).
   - Upstream Linux `virtgpu_vq.c` submits `cursorq` commands (`UPDATE_CURSOR`, `MOVE_CURSOR`) with **zero** device-writable descriptors (`incnt = 0`). When a command succeeds with `RESP_OK_NODATA` and the chain has `0` writable bytes, the device completes the chain with `used.len = 0`.
   - If a `controlq` command requires writing a response of `R` bytes but the driver supplied fewer than `R` writable bytes (and `> 0`), the device MUST clamp writes to the available writable length (never overflowing guest buffers) and report the exact byte count written in `used.len` (or return `VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER` if `>= 24` writable bytes exist).
3. **Transport errors vs. command-level semantic errors:**
   - **Fatal transport / ring errors** (avail ahead by `> Q`, descriptor index `>= Q`, loop exceeding `Q`, readable-after-writable, GPA outside valid guest RAM, unnegotiated `INDIRECT` flag, total chain bytes `> 2^32`): set `DEVICE_NEEDS_RESET` (`0x40`) in `device_status`, assert config-change IRQ, and stop processing all queues until guest resets the device.
   - **Command-level semantic errors** (truncated request `< 24` bytes, unknown command opcode, unknown `resource_id`/`ctx_id`/`scanout_id`, out-of-bounds rectangle/offset, unsupported format, allocation failure, resource limit reached): do **NOT** set `DEVICE_NEEDS_RESET`. Write a 24-byte `virtio_gpu_ctrl_hdr` with the appropriate `VIRTIO_GPU_RESP_ERR_*` code (preserving fence fields if `FLAG_FENCE` was set), set `used.len = 24`, and continue serving the queue normally.

---

## 4. Control Header & Per-Ring Fence Semantics

### 4.1 Fixed 24-Byte Control Header (`virtio_gpu_ctrl_hdr`)

Every request and every response on both `controlq` and `cursorq` begins with this exact 24-byte header:

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 4 | `le32` | `type` | Request command code (`VIRTIO_GPU_CMD_*`) or response code (`VIRTIO_GPU_RESP_*`). |
| `0x04` | 4 | `le32` | `flags` | Bit 0 (`0x0000_0001`): `VIRTIO_GPU_FLAG_FENCE`.<br>Bit 1 (`0x0000_0002`): `VIRTIO_GPU_FLAG_INFO_RING_IDX` (requires `VIRTIO_GPU_F_CONTEXT_INIT`).<br>Bits `[31:2]`: Reserved (`0`). |
| `0x08` | 8 | `le64` | `fence_id` | 64-bit fence sequence number when `VIRTIO_GPU_FLAG_FENCE` is set; `0` otherwise. |
| `0x10` | 4 | `le32` | `ctx_id` | 3D rendering context ID (`0` for non-context / 2D commands). |
| `0x14` | 1 | `u8` | `ring_idx` | Context-specific synchronization timeline index in **`0..=63`** inclusive (valid when `VIRTIO_GPU_FLAG_INFO_RING_IDX` is set; must be `0` otherwise). |
| `0x15` | 3 | `u8[3]` | `padding` | Reserved padding (`0, 0, 0`). |

### 4.2 Asynchronous Execution & Per-Ring Timeline Ordering (Critical for Venus)

1. **Unfenced requests (`flags & VIRTIO_GPU_FLAG_FENCE == 0`):**
   - The device MAY enqueue the work asynchronously and return the descriptor chain to `controlq`'s used ring immediately with `resp.flags = 0`, `resp.fence_id = 0`, `resp.ctx_id = 0`, `resp.ring_idx = 0`.
   - Exception: an unfenced Venus `SUBMIT_3D` that carries `vkWaitRingSeqnoMESA` or `vkDestroyRingMESA` and is not yet satisfied orders the commands behind it. Linux sends such a wait, `RESOURCE_CREATE_BLOB` and `RESOURCE_MAP_BLOB` in one kick, all unfenced, and the map with `ctx_id = 0`. The device MUST hold the wait, later submissions and host blobs of that context, and every command that names a held resource, in submission order. It MUST NOT hold anything else or block its own thread.
2. **Fenced requests (`flags & VIRTIO_GPU_FLAG_FENCE != 0`):**
   - The device MUST hold the descriptor chain and MUST NOT place it in the used ring until command execution (including GPU submission completion associated with that timeline) has finished.
   - When returning the response, the device MUST:
     - set `VIRTIO_GPU_FLAG_FENCE` in `resp.flags`,
     - copy `req.fence_id` verbatim into `resp.fence_id`,
     - if `VIRTIO_GPU_FLAG_INFO_RING_IDX` was set in `req.flags`, echo `VIRTIO_GPU_FLAG_INFO_RING_IDX` in `resp.flags`, `req.ctx_id` in `resp.ctx_id`, and `req.ring_idx` in `resp.ring_idx`.
3. **Timeline key & validation:**
   - If `FLAG_INFO_RING_IDX` is set and `VIRTIO_GPU_F_CONTEXT_INIT` was **not** negotiated, or `ring_idx > 63`: fail with `VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER`.
   - If `FLAG_INFO_RING_IDX` is **not** set: timeline key is the single **global legacy timeline**.
   - If `FLAG_INFO_RING_IDX` **is** set: timeline key is the tuple `(ctx_id, ring_idx)` (`64` independent timelines per context).
4. **Cumulative sequence completion invariant:**
   - Within a given timeline `(ctx_id, ring_idx)`, `fence_id` acts as a monotonic sequence number.
   - Whenever the hardware/host GPU completes the work associated with `fence_id = F` on timeline `T`, the device MUST complete and return to the used ring **all** outstanding fenced requests on timeline `T` with `fence_id <= F` (in ascending `fence_id` order), and deliver a used-buffer interrupt.
5. **Cross-timeline independence (out-of-order `controlq` completion):**
   - Venus assigns distinct `ring_idx` values to independent Vulkan queues / ring threads (e.g., transfer queue, graphics queue, Venus protocol reply ring).
   - A stalled or long-running GPU submission on `(ctx_A, ring_1)` MUST **NEVER** block completion of fenced or unfenced commands on `(ctx_A, ring_2)`, `(ctx_B, ring_0)`, or unfenced `controlq` management commands (`GET_DISPLAY_INFO`, `RESOURCE_CREATE_BLOB`, `RESOURCE_MAP_BLOB`).
   - Consequently, `controlq` completions are naturally out-of-order across timelines, which is why `VIRTIO_F_IN_ORDER` MUST remain disabled.
6. **Fence-on-error rule:**
   - If a fenced request fails validation synchronously (returning `VIRTIO_GPU_RESP_ERR_*`), the device MUST still echo `VIRTIO_GPU_FLAG_FENCE` and `req.fence_id` (and ring metadata if set) in the error response header so the guest's `dma_fence` waiter is signaled rather than deadlocking, while preserving completion order for any earlier still-pending fences on the same timeline.

---

## 5. Complete Command & Response Wire Layouts

### 5.1 Master Opcode & Response Registry

**Commands (`hdr.type` in requests):**

| Hex | Name | Queue | Feature Gate | Request Bytes | Success Response (`hdr.type`, Bytes) |
|---:|---|---|---|---:|---|
| `0x0100` | `VIRTIO_GPU_CMD_GET_DISPLAY_INFO` | `controlq` | Core | 24 | `OK_DISPLAY_INFO` (`0x1101`, 408) |
| `0x0101` | `VIRTIO_GPU_CMD_RESOURCE_CREATE_2D` | `controlq` | Core | 40 | `OK_NODATA` (`0x1100`, 24) |
| `0x0102` | `VIRTIO_GPU_CMD_RESOURCE_UNREF` | `controlq` | Core | 32 | `OK_NODATA` (`0x1100`, 24) |
| `0x0103` | `VIRTIO_GPU_CMD_SET_SCANOUT` | `controlq` | Core | 48 | `OK_NODATA` (`0x1100`, 24) |
| `0x0104` | `VIRTIO_GPU_CMD_RESOURCE_FLUSH` | `controlq` | Core | 48 | `OK_NODATA` (`0x1100`, 24) |
| `0x0105` | `VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D` | `controlq` | Core | 56 | `OK_NODATA` (`0x1100`, 24) |
| `0x0106` | `VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING` | `controlq` | Core | `32 + 16*N` | `OK_NODATA` (`0x1100`, 24) |
| `0x0107` | `VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING` | `controlq` | Core | 32 | `OK_NODATA` (`0x1100`, 24) |
| `0x0108` | `VIRTIO_GPU_CMD_GET_CAPSET_INFO` | `controlq` | Core / `VIRGL` | 32 | `OK_CAPSET_INFO` (`0x1102`, 40) |
| `0x0109` | `VIRTIO_GPU_CMD_GET_CAPSET` | `controlq` | Core / `VIRGL` | 32 | `OK_CAPSET` (`0x1103`, `24 + size`) |
| `0x010A` | `VIRTIO_GPU_CMD_GET_EDID` | `controlq` | `EDID` (1) | 32 | `OK_EDID` (`0x1104`, 1056) |
| `0x010B` | `VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID` | `controlq` | `RESOURCE_UUID` (2) | 32 | `OK_RESOURCE_UUID` (`0x1105`, 40) |
| `0x010C` | `VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB` | `controlq` | `RESOURCE_BLOB` (3) | `56 + 16*N` | `OK_NODATA` (`0x1100`, 24) |
| `0x010D` | `VIRTIO_GPU_CMD_SET_SCANOUT_BLOB` | `controlq` | `RESOURCE_BLOB` (3) | 96 | `OK_NODATA` (`0x1100`, 24) |
| `0x0200` | `VIRTIO_GPU_CMD_CTX_CREATE` | `controlq` | `VIRGL` (0) | 96 | `OK_NODATA` (`0x1100`, 24) |
| `0x0201` | `VIRTIO_GPU_CMD_CTX_DESTROY` | `controlq` | `VIRGL` (0) | 24 | `OK_NODATA` (`0x1100`, 24) |
| `0x0202` | `VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE` | `controlq` | `VIRGL` (0) | 32 | `OK_NODATA` (`0x1100`, 24) |
| `0x0203` | `VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE` | `controlq` | `VIRGL` (0) | 32 | `OK_NODATA` (`0x1100`, 24) |
| `0x0204` | `VIRTIO_GPU_CMD_RESOURCE_CREATE_3D` | `controlq` | `VIRGL` (0) | 72 | `OK_NODATA` (`0x1100`, 24) |
| `0x0205` | `VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D` | `controlq` | `VIRGL` (0) | 72 | `OK_NODATA` (`0x1100`, 24) |
| `0x0206` | `VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D` | `controlq` | `VIRGL` (0) | 72 | `OK_NODATA` (`0x1100`, 24) |
| `0x0207` | `VIRTIO_GPU_CMD_SUBMIT_3D` | `controlq` | `VIRGL` (0) | `32 + size` | `OK_NODATA` (`0x1100`, 24) |
| `0x0208` | `VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB` | `controlq` | `RESOURCE_BLOB` + SHM | 40 | `OK_MAP_INFO` (`0x1106`, 32) |
| `0x0209` | `VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB` | `controlq` | `RESOURCE_BLOB` + SHM | 32 | `OK_NODATA` (`0x1100`, 24) |
| `0x0300` | `VIRTIO_GPU_CMD_UPDATE_CURSOR` | `cursorq` | Core | 56 | `OK_NODATA` (`0x1100`, 24 or 0) |
| `0x0301` | `VIRTIO_GPU_CMD_MOVE_CURSOR` | `cursorq` | Core | 56 | `OK_NODATA` (`0x1100`, 24 or 0) |

**Response Codes (`hdr.type` in responses):**

| Hex | Name | Meaning |
|---:|---|---|
| `0x1100` | `VIRTIO_GPU_RESP_OK_NODATA` | Success, 24-byte header only. |
| `0x1101` | `VIRTIO_GPU_RESP_OK_DISPLAY_INFO` | Success, 408-byte display info payload. |
| `0x1102` | `VIRTIO_GPU_RESP_OK_CAPSET_INFO` | Success, 40-byte capset metadata payload. |
| `0x1103` | `VIRTIO_GPU_RESP_OK_CAPSET` | Success, `24 + N`-byte capset data payload. |
| `0x1104` | `VIRTIO_GPU_RESP_OK_EDID` | Success, 1056-byte EDID payload. |
| `0x1105` | `VIRTIO_GPU_RESP_OK_RESOURCE_UUID` | Success, 40-byte UUID payload. |
| `0x1106` | `VIRTIO_GPU_RESP_OK_MAP_INFO` | Success, 32-byte blob mapping info payload. |
| `0x1200` | `VIRTIO_GPU_RESP_ERR_UNSPEC` | Unspecified device/backend error (24B). |
| `0x1201` | `VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY` | Host memory or per-VM quota exhausted (24B). |
| `0x1202` | `VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID` | `scanout_id >= num_scanouts` (24B). |
| `0x1203` | `VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID` | Resource ID `0`, unknown, duplicate on create, or busy/mapped on unref (24B). |
| `0x1204` | `VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID` | Context ID `0`, unknown, or duplicate on create (24B). |
| `0x1205` | `VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER` | Invalid field, format, flags, alignment, bounds, or disabled feature (24B). |

### 5.2 Common Sub-Structures & Pixel Formats

Coordinate origin is `(0, 0)` at top-left; `+x` moves right, `+y` moves down.

- **`virtio_gpu_rect` (16 bytes):** `+0x00 le32 x`, `+0x04 le32 y`, `+0x08 le32 width`, `+0x0C le32 height`.
- **`virtio_gpu_box` (24 bytes):** `+0x00 le32 x`, `+0x04 le32 y`, `+0x08 le32 z`, `+0x0C le32 w`, `+0x10 le32 h`, `+0x14 le32 d`.
- **`virtio_gpu_mem_entry` (16 bytes):** `+0x00 le64 addr` (guest-physical address), `+0x08 le32 length` (byte length), `+0x0C le32 padding` (`0`).
- **`virtio_gpu_cursor_pos` (16 bytes):** `+0x00 le32 scanout_id`, `+0x04 le32 x`, `+0x08 le32 y`, `+0x0C le32 padding` (`0`).

**2D / Scanout Pixel Formats (`enum virtio_gpu_formats`, all 4 bytes per pixel, byte order in memory from lowest address to highest):**

| Value | Name | Byte Layout (`[0], [1], [2], [3]`) |
|---:|---|---|
| `1` | `VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM` | `B, G, R, A` |
| `2` | `VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM` | `B, G, R, X` |
| `3` | `VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM` | `A, R, G, B` |
| `4` | `VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM` | `X, R, G, B` |
| `67` | `VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM` | `R, G, B, A` |
| `68` | `VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM` | `X, B, G, R` |
| `121` | `VIRTIO_GPU_FORMAT_A8B8G8R8_UNORM` | `A, B, G, R` |
| `134` | `VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM` | `R, G, B, X` |

### 5.3 Core 2D & Display Commands

#### `VIRTIO_GPU_CMD_GET_DISPLAY_INFO` (`0x0100`) -> `VIRTIO_GPU_RESP_OK_DISPLAY_INFO` (`0x1101`)
- Request: bare 24-byte `hdr`.
- Response: 408 bytes (`24 + 16 * 24`):

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x1101`. |
| `0x18 + 24*i` (`i = 0..15`) | 16 | `rect` | `pmodes[i].r` | Preferred `(x, y, width, height)` for scanout `i`. |
| `0x28 + 24*i` | 4 | `le32` | `pmodes[i].enabled` | `1` if scanout `i` is connected/active; `0` if disabled. |
| `0x2C + 24*i` | 4 | `le32` | `pmodes[i].flags` | Reserved (`0`). |

*Headless note:* For headless Vulkan microVMs, report `num_scanouts = 1` and either `pmodes[0].enabled = 0` (driver may fall back to `1024x768`) or a virtual offscreen mode (e.g., `enabled = 1`, `1280x720`) backed by a no-op/offscreen sink.

#### `VIRTIO_GPU_CMD_GET_EDID` (`0x010A`) -> `VIRTIO_GPU_RESP_OK_EDID` (`0x1104`)
Requires `VIRTIO_GPU_F_EDID` (bit 1).
- Request (32 bytes): `0x00` `hdr` (24B), `0x18` `le32 scanout` (4B; must be `< num_scanouts`), `0x1C` `le32 padding` (4B).
- Response (1056 bytes): `0x00` `hdr` (24B, `type = 0x1104`), `0x18` `le32 size` (4B; valid VESA EDID length `<= 1024`, typically `128` or `256`, or `0` if no EDID), `0x1C` `le32 padding` (4B), `0x20` `u8 edid[1024]`.

#### `VIRTIO_GPU_CMD_RESOURCE_CREATE_2D` (`0x0101`)
Request (40 bytes):

| Offset | Size | Type | Field | Validation |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x0101`. |
| `0x18` | 4 | `le32` | `resource_id` | Guest-chosen; MUST be `!= 0` and not already live in this VM (`ERR_INVALID_RESOURCE_ID` otherwise). |
| `0x1C` | 4 | `le32` | `format` | Must be in `virtio_gpu_formats` (`ERR_INVALID_PARAMETER` otherwise). |
| `0x20` | 4 | `le32` | `width` | Must be `> 0` and within VM max dimension (e.g., `<= 16384`). |
| `0x24` | 4 | `le32` | `height` | Must be `> 0`; `width * height * 4` MUST NOT overflow or exceed resource byte cap. |

#### `VIRTIO_GPU_CMD_RESOURCE_UNREF` (`0x0102`)
- Request (32 bytes): `0x00` `hdr` (24B), `0x18` `le32 resource_id` (4B), `0x1C` `le32 padding` (4B).
- Destroys the host resource, detaches any remaining guest backing, and clears any scanout referencing it. **For mapped host-visible blob resources:** MUST reject with `VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID` (or `ERR_UNSPEC`) if still mapped in the SHM BAR — guest MUST issue `RESOURCE_UNMAP_BLOB` first (see §5.6 & §6.3).

#### `VIRTIO_GPU_CMD_SET_SCANOUT` (`0x0103`)
Request (48 bytes): `0x00` `hdr` (24B), `0x18` `rect r` (16B), `0x28` `le32 scanout_id` (4B), `0x2C` `le32 resource_id` (4B).
- `scanout_id >= num_scanouts` -> `ERR_INVALID_SCANOUT_ID`.
- `resource_id == 0` disables `scanout_id` (`r` ignored).
- Otherwise `resource_id` MUST exist and `r` MUST lie completely within `[0..width, 0..height]` of the resource (checked with overflow-safe addition). Multiple scanouts MAY reference the same resource (mirroring or tiled sub-rectangles).

#### `VIRTIO_GPU_CMD_RESOURCE_FLUSH` (`0x0104`)
- Request (48 bytes): `0x00` `hdr` (24B), `0x18` `rect r` (16B), `0x28` `le32 resource_id` (4B), `0x2C` `le32 padding` (4B).
- Flushes dirty rectangle `r` (clamped/validated against resource bounds) to every scanout currently bound to `resource_id` (or notifies MakepadOS WM compositor / completes as no-op in headless mode).

#### `VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D` (`0x0105`)
Request (56 bytes):

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x0105`. |
| `0x18` | 16 | `rect` | `r` | Destination rectangle `(x, y, width, height)` in resource pixels (`r` must fit within resource dimensions). |
| `0x28` | 8 | `le64` | `offset` | Starting byte offset into the linear guest backing store (typically `r.y * stride + r.x * 4`, where `stride = res.width * 4`). |
| `0x30` | 4 | `le32` | `resource_id` | Target 2D resource (must have attached backing). |
| `0x34` | 4 | `le32` | `padding` | `0`. |

Copies `r.height` rows of `r.width * 4` bytes starting at guest backing byte offset `offset + row * res.width * 4` into host resource pixels `(r.x, r.y + row)`.

#### `VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING` (`0x0106`)
- Fixed header (32 bytes): `0x00` `hdr` (24B), `0x18` `le32 resource_id` (4B), `0x1C` `le32 nr_entries` (4B).
- Immediately followed by `nr_entries` × 16-byte `virtio_gpu_mem_entry` elements (`total_req = 32 + 16 * nr_entries`).
- Binds a guest scatter-gather list as the backing storage of `resource_id` (error if resource unknown, already has backing, `nr_entries` exceeds cap, or any SG range fails `GuestMemory` validation).

#### `VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING` (`0x0107`)
- Request (32 bytes): `0x00` `hdr` (24B), `0x18` `le32 resource_id` (4B), `0x1C` `le32 padding` (4B).
- Releases the attached guest SG backing list for `resource_id`.

#### `VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID` (`0x010B`) -> `VIRTIO_GPU_RESP_OK_RESOURCE_UUID` (`0x1105`)
Requires `VIRTIO_GPU_F_RESOURCE_UUID` (bit 2).
- Request (32 bytes): `0x00` `hdr` (24B), `0x18` `le32 resource_id` (4B), `0x1C` `le32 padding` (4B).
- Response (40 bytes): `0x00` `hdr` (24B, `type = 0x1105`), `0x18` `u8 uuid[16]` (16-byte RFC 4122 UUID identifying the exported host resource).

### 5.4 Capability Sets (`GET_CAPSET_INFO` and `GET_CAPSET`)

#### `VIRTIO_GPU_CMD_GET_CAPSET_INFO` (`0x0108`) -> `VIRTIO_GPU_RESP_OK_CAPSET_INFO` (`0x1102`)
- Request (32 bytes): `0x00` `hdr` (24B), `0x18` `le32 capset_index` (4B; MUST be `< config.num_capsets`, else `ERR_INVALID_PARAMETER`), `0x1C` `le32 padding` (4B).
- Response (40 bytes):

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x1102`. |
| `0x18` | 4 | `le32` | `capset_id` | Capability set ID (see table below). |
| `0x1C` | 4 | `le32` | `capset_max_version` | Maximum version supported for this capset (`0` for Venus v0). |
| `0x20` | 4 | `le32` | `capset_max_size` | Maximum payload byte size returned by `GET_CAPSET` (excluding 24B `hdr`). |
| `0x24` | 4 | `le32` | `padding` | `0`. |

**Standardized & Linux UAPI `capset_id` values:**

| `capset_id` | Name | Protocol | Provenance |
|---:|---|---|---|
| `1` | `VIRTIO_GPU_CAPSET_VIRGL` | Virgl v1 (Gallium OpenGL) | OASIS VirtIO |
| `2` | `VIRTIO_GPU_CAPSET_VIRGL2` | Virgl v2 (Gallium OpenGL) | OASIS VirtIO |
| `3` | `VIRTIO_GPU_CAPSET_GFXSTREAM` (`GFXSTREAM_VULKAN`) | Gfxstream GLES/Vulkan | OASIS VirtIO |
| `4` | `VIRTIO_GPU_CAPSET_VENUS` | **Mesa Venus (Vulkan wire protocol)** | OASIS VirtIO |
| `5` | `VIRTIO_GPU_CAPSET_CROSS_DOMAIN` | Cross-domain Wayland/display proxy | OASIS VirtIO |
| `6` | `VIRTIO_GPU_CAPSET_DRM` | Native DRM context | `[COMMUNITY-RE]` Linux UAPI |

#### `VIRTIO_GPU_CMD_GET_CAPSET` (`0x0109`) -> `VIRTIO_GPU_RESP_OK_CAPSET` (`0x1103`)
- Request (32 bytes): `0x00` `hdr` (24B), `0x18` `le32 capset_id` (4B), `0x1C` `le32 capset_version` (4B; must be `<= capset_max_version`).
- Response (`24 + capset_size` bytes): `0x00` `hdr` (24B, `type = 0x1103`), `0x18` `u8 capset_data[capset_size]`.
- For `capset_id = 4` (`VIRTIO_GPU_CAPSET_VENUS`), the exact `capset_data` struct layout (wire format version, Vulkan API version, `supports_blob_id_0`, `allow_fences`, etc.) is owned by the companion Stage-A specification `vmm.venus-wire` (`os/docs/hw/vmm/venus-wire.md`). The `virtio-gpu` transport simply copies the serialized Venus capset bytes into `capset_data` and reports `24 + capset_size` in `used.len`.

### 5.5 3D & Context Init Commands (`0x0200..=0x0207`)

All commands in this subsection require `VIRTIO_GPU_F_VIRGL` (bit 0).

#### `VIRTIO_GPU_CMD_CTX_CREATE` (`0x0200`)
Request (96 bytes):

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x0200`; `hdr.ctx_id` is the guest-assigned context ID (`!= 0`, must not already exist). |
| `0x18` | 4 | `le32` | `nlen` | Byte length of `debug_name` (clamp/validate `<= 64`). |
| `0x1C` | 4 | `le32` | `context_init` | If `VIRTIO_GPU_F_CONTEXT_INIT` (bit 4) negotiated: low 8 bits (`context_init & 0x0000_00FF`, `VIRTIO_GPU_CONTEXT_INIT_CAPSET_ID_MASK`) specify the `capset_id` (e.g., `4` for Venus); `0` selects the device default. Upper 24 bits MUST be `0` (`ERR_INVALID_PARAMETER` if unknown capset or non-zero reserved bits). |
| `0x20` | 64 | `u8[64]` | `debug_name` | Optional ASCII/UTF-8 label (`nlen` bytes; not guaranteed NUL-terminated; untrusted input). |

#### `VIRTIO_GPU_CMD_CTX_DESTROY` (`0x0201`)
- Request (24 bytes): bare `hdr` (`type = 0x0201`, target identified by `hdr.ctx_id`).
- Destroys the context, detaches all resources from it, cancels/drains context timelines, and frees its host GPU VA space / channel state.

#### `VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE` (`0x0202`) & `VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE` (`0x0203`)
- Request (32 bytes): `0x00` `hdr` (24B, target context in `hdr.ctx_id`), `0x18` `le32 resource_id` (4B), `0x1C` `le32 padding` (4B).
- Attaches or detaches `resource_id` from context `hdr.ctx_id` (validates both IDs exist; `ERR_INVALID_CONTEXT_ID` / `ERR_INVALID_RESOURCE_ID`). Venus uses `CTX_ATTACH_RESOURCE` to bind guest-memory command-ring blobs and shared buffers into a Venus context before `SUBMIT_3D` references them.

#### `VIRTIO_GPU_CMD_RESOURCE_CREATE_3D` (`0x0204`) `[COMMUNITY-RE]`
*(Struct layout defined by Linux UAPI `virtio_gpu.h` and virglrenderer; referenced by name in OASIS VirtIO GPU.)*
Request (72 bytes):

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x0204`. |
| `0x18` | 4 | `le32` | `resource_id` | New non-zero resource ID. |
| `0x1C` | 4 | `le32` | `target` | Texture/buffer target enum (Gallium/Virgl target). |
| `0x20` | 4 | `le32` | `format` | Virgl/Gallium pixel format ID. |
| `0x24` | 4 | `le32` | `bind` | Usage bind bitmask. |
| `0x28` | 4 | `le32` | `width` | Width in pixels/bytes. |
| `0x2C` | 4 | `le32` | `height` | Height in pixels (`>= 1`). |
| `0x30` | 4 | `le32` | `depth` | Depth (`>= 1`). |
| `0x34` | 4 | `le32` | `array_size` | Array layers (`>= 1`). |
| `0x38` | 4 | `le32` | `last_level` | Highest mip level (`0` = base level only). |
| `0x3C` | 4 | `le32` | `nr_samples` | MSAA sample count. |
| `0x40` | 4 | `le32` | `flags` | Bit `0` (`0x0000_0001`): `VIRTIO_GPU_RESOURCE_FLAG_Y_0_TOP`. |
| `0x44` | 4 | `le32` | `padding` | `0`. |

*(Note: Venus Vulkan contexts allocate resources exclusively via `RESOURCE_CREATE_BLOB`, not `RESOURCE_CREATE_3D`. A Venus-only device may reject `RESOURCE_CREATE_3D` with `VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER` when no Virgl capset is advertised.)*

#### `VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D` (`0x0205`) & `VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D` (`0x0206`) `[COMMUNITY-RE]`
Request (72 bytes):

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x0205` (guest -> host) or `0x0206` (host -> guest); context in `hdr.ctx_id`. |
| `0x18` | 24 | `box` | `box` | 3D sub-region `(x, y, z, w, h, d)`. |
| `0x30` | 8 | `le64` | `offset` | Byte offset into guest backing storage. |
| `0x38` | 4 | `le32` | `resource_id` | Target 3D or blob resource. |
| `0x3C` | 4 | `le32` | `level` | Mipmap level. |
| `0x40` | 4 | `le32` | `stride` | Row stride in bytes (`0` = tightly packed). |
| `0x44` | 4 | `le32` | `layer_stride` | 2D slice/layer stride in bytes (`0` = tightly packed). |

*(Valid on `HOST3D_GUEST` / `GUEST` blob resources as well as 3D resources when `VIRTIO_GPU_F_VIRGL` is negotiated.)*

#### `VIRTIO_GPU_CMD_SUBMIT_3D` (`0x0207`) `[COMMUNITY-RE]`
Request (`32 + size` bytes):

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x0207`; target context in `hdr.ctx_id`; optional `FLAG_FENCE` + `FLAG_INFO_RING_IDX` (`ring_idx`). |
| `0x18` | 4 | `le32` | `size` | Byte length of the opaque command stream immediately following byte `0x1F`. |
| `0x1C` | 4 | `le32` | `padding` | `0`. |
| `0x20` | `size` | `u8[size]` | `cmd_stream` | Opaque context-specific command bytes (for Venus: `vmm.venus-wire` `ccmd` messages such as `set_reply_shmem`, `ring_create`, `ring_notify`, `ring_submit`, `ring_destroy`). |

Validation: `hdr.ctx_id` must identify a live context; remaining readable descriptor bytes MUST be `>= size`; `size` MUST be `<= max_submit_bytes`. For Venus contexts, `SUBMIT_3D` is the control-plane doorbell/command channel that registers shared-memory Venus rings and notifies the host decoder (`os/docs/hw/vmm/venus-wire.md`).

### 5.6 Resource Blobs & Host-Visible SHM Commands (`0x010C`, `0x010D`, `0x0208`, `0x0209`)

All four commands require `VIRTIO_GPU_F_RESOURCE_BLOB` (bit 3); `MAP_BLOB` and `UNMAP_BLOB` additionally require a `VIRTIO_GPU_SHM_ID_HOST_VISIBLE` (`shmid = 1`) PCI shared memory capability.

#### `VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB` (`0x010C`)
Fixed header (56 bytes), followed by `nr_entries` × 16-byte `virtio_gpu_mem_entry` elements:

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x010C`; `hdr.ctx_id` identifies the owning context for `HOST3D`/`HOST3D_GUEST` blobs (`0` permitted for `GUEST`-only blobs). |
| `0x18` | 4 | `le32` | `resource_id` | New non-zero resource ID unique within VM. |
| `0x1C` | 4 | `le32` | `blob_mem` | Backing domain (MUST be non-zero; see table below). |
| `0x20` | 4 | `le32` | `blob_flags` | Usage bitmask (see table below). |
| `0x24` | 4 | `le32` | `nr_entries` | Count of trailing `virtio_gpu_mem_entry` items (`0` allowed for `HOST3D`, or for deferred `ATTACH_BACKING` on `GUEST`/`HOST3D_GUEST`). |
| `0x28` | 8 | `le64` | `blob_id` | Context-local object identifier created earlier via `SUBMIT_3D` (mandatory for `HOST3D` and `HOST3D_GUEST`; `0` for `GUEST`-only blobs such as Venus shmem rings). |
| `0x30` | 8 | `le64` | `size` | Logical byte size of blob (`> 0`; if `VIRTIO_GPU_F_BLOB_ALIGNMENT` negotiated, MUST be a multiple of `config.blob_alignment`). |

**`blob_mem` values:**

| Value | Name | Requires `VIRGL` | Backing Semantics & Venus Role |
|---:|---|---|---|
| `0x0001` | `VIRTIO_GPU_BLOB_MEM_GUEST` | No | Guest-RAM-only blob (pages supplied via trailing `mem_entry` or `ATTACH_BACKING`). Used by Venus for guest-allocated protocol command/reply shmem rings. |
| `0x0002` | `VIRTIO_GPU_BLOB_MEM_HOST3D` | **Yes** | Host-allocated 3D object identified by `(hdr.ctx_id, blob_id)`. `nr_entries` MUST be `0`. Eligible for `RESOURCE_MAP_BLOB` when `USE_MAPPABLE` is set. Used by Venus for host-visible Vulkan `VkDeviceMemory` allocations and staging/readback buffers. |
| `0x0003` | `VIRTIO_GPU_BLOB_MEM_HOST3D_GUEST` | **Yes** | Host-allocated 3D object (`blob_id`) paired with guest-RAM shadow backing (`mem_entry` / `ATTACH_BACKING`), synchronized via `TRANSFER_TO/FROM_HOST_3D`. |

**`blob_flags` bitmask:**

| Bit | Value | Name | Meaning |
|---:|---:|---|---|
| `0` | `0x0001` | `VIRTIO_GPU_BLOB_FLAG_USE_MAPPABLE` | Blob may be mapped into the host-visible SHM BAR via `RESOURCE_MAP_BLOB` (valid for `HOST3D` blobs). |
| `1` | `0x0002` | `VIRTIO_GPU_BLOB_FLAG_USE_SHAREABLE` | Blob may be shared between guest DRM clients (e.g., `dma-buf` export inside guest). |
| `2` | `0x0004` | `VIRTIO_GPU_BLOB_FLAG_USE_CROSS_DEVICE` | Blob may be exported across virtio devices (requires `RESOURCE_UUID` if exported by UUID). |

Any unknown `blob_mem` value (`0` or `> 3`) or unknown `blob_flags` bits (`& !0x7 != 0`) MUST return `VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER`.

#### `VIRTIO_GPU_CMD_SET_SCANOUT_BLOB` (`0x010D`)
Request (96 bytes):

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x010D`. |
| `0x18` | 16 | `rect` | `r` | Displayed sub-rectangle `(x, y, width, height)` within `width × height`. |
| `0x28` | 4 | `le32` | `scanout_id` | Target scanout (`< num_scanouts`). |
| `0x2C` | 4 | `le32` | `resource_id` | Target blob resource (`0` disables scanout). |
| `0x30` | 4 | `le32` | `width` | Full image width in pixels. |
| `0x34` | 4 | `le32` | `height` | Full image height in pixels. |
| `0x38` | 4 | `le32` | `format` | Pixel format from `virtio_gpu_formats`. |
| `0x3C` | 4 | `le32` | `padding` | `0`. |
| `0x40` | 16 | `le32[4]` | `strides` | Per-plane row stride in bytes (plane 0..3; plane 0 >= `width * 4` for single-plane formats). |
| `0x50` | 16 | `le32[4]` | `offsets` | Per-plane starting byte offset within the blob (must lie within `blob.size`). |

#### `VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB` (`0x0208`) -> `VIRTIO_GPU_RESP_OK_MAP_INFO` (`0x1106`)
Request (40 bytes):

| Offset | Size | Type | Field | Validation |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x0208`. |
| `0x18` | 4 | `le32` | `resource_id` | Must be a live `HOST3D` blob created with `USE_MAPPABLE`, and **MUST NOT already be mapped**. |
| `0x1C` | 4 | `le32` | `padding` | `0`. |
| `0x20` | 8 | `le64` | `offset` | Byte offset within `SHM_ID_HOST_VISIBLE` BAR. Must be page-aligned (and aligned to `blob_alignment` if negotiated), `[offset, offset + aligned_size)` MUST fit within SHM BAR length without overflow or overlap with any active mapping. |

Response (32 bytes):

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x1106`. |
| `0x18` | 4 | `le32` | `map_info` | Low 4 bits (`& 0x0F`, `VIRTIO_GPU_MAP_CACHE_MASK`) encode guest CPU mapping cacheability (see table below); bits `[31:4]` reserved `0`. |
| `0x1C` | 4 | `le32` | `padding` | `0`. |

**`map_info` cacheability values (`map_info & 0x0F`):**

| Value | Name | Guest CPU Page Attributes & Use Case |
|---:|---|---|
| `0x00` | `VIRTIO_GPU_MAP_CACHE_NONE` | Unspecified / invalid for live mappings (do not return on success). |
| `0x01` | `VIRTIO_GPU_MAP_CACHE_CACHED` | Write-Back (`WB`) cacheable — coherent host system RAM / Apple Silicon unified memory. |
| `0x02` | `VIRTIO_GPU_MAP_CACHE_UNCACHED` | Uncached (`UC`) — strongly ordered device/MMIO memory. |
| `0x03` | `VIRTIO_GPU_MAP_CACHE_WC` | Write-Combining (`WC`) — pinned discrete GPU BAR / non-coherent host-visible VRAM or staging buffers. |

#### `VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB` (`0x0209`)
- Request (32 bytes): `0x00` `hdr` (24B), `0x18` `le32 resource_id` (4B), `0x1C` `le32 padding` (4B).
- Response: `VIRTIO_GPU_RESP_OK_NODATA` (24B) — returned **only after** EPT/NPT/Stage-2 unmapping AND cross-vCPU TLB shootdown have completed (see §6.3).
- Returns `ERR_INVALID_RESOURCE_ID` if `resource_id` is unknown or not currently mapped.

**Mandatory blob teardown order:** `RESOURCE_UNMAP_BLOB` MUST complete before `RESOURCE_UNREF`. Attempting `RESOURCE_UNREF` while mapped fails with `VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID`.

### 5.7 Cursor Queue Commands (`0x0300..=0x0301`)

Both `VIRTIO_GPU_CMD_UPDATE_CURSOR` (`0x0300`) and `VIRTIO_GPU_CMD_MOVE_CURSOR` (`0x0301`) share the same 56-byte request layout on `cursorq` (queue 1):

| Offset | Size | Type | Field | Description |
|---|---:|---|---|---|
| `0x00` | 24 | `ctrl_hdr` | `hdr` | `type = 0x0300` or `0x0301`. |
| `0x18` | 16 | `cursor_pos` | `pos` | `scanout_id` (`+0x18`), `x` (`+0x1C`), `y` (`+0x20`), `padding` (`+0x24`). |
| `0x28` | 4 | `le32` | `resource_id` | 64×64 ARGB cursor resource (`0` hides cursor). Ignored for `MOVE_CURSOR`. |
| `0x2C` | 4 | `le32` | `hot_x` | Cursor hotspot X (`0..64`). Ignored for `MOVE_CURSOR`. |
| `0x30` | 4 | `le32` | `hot_y` | Cursor hotspot Y (`0..64`). Ignored for `MOVE_CURSOR`. |
| `0x34` | 4 | `le32` | `padding` | `0`. |

---

## 6. Guest-Physical Memory, EPT/NPT SHM Lifecycle & Security Invariants

The guest kernel and guest userspace are **untrusted**. MakepadOS's VMM crate (`os/vmm`) forbids `unsafe` and must never panic, perform out-of-bounds reads/writes, leak host memory, or permit a guest to disrupt the host GPU or another VM.

### 6.1 MakepadOS Guest-Physical Address Space Placement `[PROVISIONAL]`

Current MakepadOS x86-64 guest memory map (`os/vmm/src/guest_mem.rs`, `os/vmm/src/boot_linux.rs`):
- Low RAM: `0x0000_0000 .. low_end` (`low_end <= 0xB000_0000`).
- ECAM: `0xB000_0000 .. 0xC000_0000` (256 MiB, MCFG segment 0, buses `0..=255`).
- Free 32-bit PCI MMIO hole: `0xC000_0000 .. 0xD000_0000` (256 MiB) and `0xD001_0000 .. 0xFEC0_0000` — suitable for `virtio-gpu` BAR0/1 (16 KiB) and BAR2/3 (8 KiB).
- VirtIO-MMIO slots: `0xD000_0000 .. 0xD001_0000` (16 × 4 KiB).
- IOAPIC / LAPIC: `0xFEC0_0000` / `0xFEE0_0000`.
- High RAM: `0x1_0000_0000 .. (0x1_0000_0000 + high_len)` (up to `HV_MAX_MEM_SLOT_BYTES`, default 64 GiB).
- **64-bit PCI Prefetchable SHM Aperture (BAR4/5):** MUST be placed above `max(0x1_0000_0000 + high_len, 0x2_0000_0000)`, aligned to BAR4/5's power-of-two size, and strictly below `1 << HvCaps::phys_addr_bits` (46–48 bits on x86-64; 36–40 bits on ARM64 EL2 IPA).
- **ACPI / PCI enumeration requirement:** `os/vmm/src/boot_linux.rs` currently emits an empty DSDT; Stage-B PCI bring-up MUST either pre-program non-overlapping BAR0/2/4 GPAs and expose matching ACPI `PCI0` `_CRS` 32-bit and 64-bit MMIO windows (or pass valid bus windows) so Linux's PCI core assigns BAR4/5 without failing `devm_request_mem_region` on the SHM aperture.

### 6.2 Scatter-Gather & Integer Overflow Validation Invariants

Every untrusted numeric field and scatter-gather entry MUST pass checked validation before allocation or memory access:

1. **Scatter-gather (`virtio_gpu_mem_entry`) validation (`ATTACH_BACKING` & `RESOURCE_CREATE_BLOB`):**
   - Check `nr_entries <= MAX_SG_ENTRIES` and `32 + nr_entries * 16` (or `56 + nr_entries * 16`) with `checked_mul`/`checked_add`, confirming `total_readable_bytes >= required_bytes`.
   - For every entry `(addr, length)`:
     - Reject `length == 0`.
     - Compute `end = addr.checked_add(u64::from(length))` — reject on overflow.
     - Validate `GuestMemory::contains(addr, u64::from(length))` — guarantees the range lies wholly inside a single guest RAM slot and **never** aliases ECAM, MMIO, IOAPIC/LAPIC, or the SHM BAR itself!
     - Accumulate total backing bytes with `checked_add` and enforce per-resource and per-VM memory caps.
   - For `RESOURCE_CREATE_2D` + `TRANSFER_TO_HOST_2D`, verify `offset + (r.y_end - 1) * stride + (r.x + r.width) * 4` (or per-row bounds) with `checked_mul`/`checked_add` against total attached backing length.
   - Copy guest bytes through `RamBacking::read`/`write` atomic word helpers (`os/abi/src/hv.rs`); never hold Rust `&[u8]`/`&mut [u8]` references over live guest RAM.
2. **Dimension, rectangle, box, and offset overflow guards:**
   - Check `r.x.checked_add(r.width) <= Some(res.width)` and `r.y.checked_add(r.height) <= Some(res.height)` (same for 3D `box.{x+w, y+h, z+d}`).
   - Check `blob_size > 0`, `blob_size % alignment == 0`, `map_offset % alignment == 0`, and `map_offset.checked_add(aligned_size) <= Some(shm_bar_len)`.
   - Check `SUBMIT_3D.size <= MAX_SUBMIT_BYTES` and `readable_remaining >= u64::from(size)` before copying command bytes into a bounded host buffer.
   - Clamp `CTX_CREATE.nlen` to `<= 64` and treat `debug_name` as untrusted bytes (never panic on non-UTF-8).

### 6.3 SHM BAR EPT/NPT Mapping, Cacheability & TLB Shootdown Lifecycle

Host-visible blob mappings (`RESOURCE_MAP_BLOB` / `RESOURCE_UNMAP_BLOB`) dynamically insert and remove host physical pages inside the guest's nested page tables (Intel EPT, AMD NPT, or ARM64 EL2 Stage-2) within the BAR4/5 GPA window `[shm_gpa_base, shm_gpa_base + shm_bar_len)`:

1. **Page-granularity & non-overlap invariants:**
   - Let `P = host_page_size` (`4096` on x86-64; `16384` on Apple Silicon). Every SHM mapping MUST have `offset % P == 0`, `mapped_len = align_up(blob.size, P)` (and `blob.size` MUST already be aligned to `blob_alignment` when negotiated), and `[offset, offset + mapped_len)` MUST NOT overlap any other live mapping in this VM's SHM interval tree.
   - **Strict non-executable SHM pages (`NX` / `XN`):** Every EPT/NPT/Stage-2 leaf mapping inside BAR4/5 MUST set Read + Write ONLY and MUST clear Execute (`EPT_EXEC = 0`, `NPT PTE_NX = 1`, ARM64 Stage-2 `XN = 1`). Guests MUST NOT execute instructions directly from GPU-shared buffers.
   - **Backing page zeroing:** Any newly allocated host pages mapped into the SHM BAR MUST be zero-initialized before mapping so no prior host or other-VM memory contents leak to the guest.
2. **Memory type / cacheability alignment (`map_info` vs. EPT/NPT/Stage-2):**
   - `VIRTIO_GPU_MAP_CACHE_CACHED` (`1`): map host backing as Write-Back (`WB`). On Intel EPT (`os/core/src/hv.rs`), `EPT_MT_WB` with `IPAT = 0` allows guest PAT `WB` -> effective `WB`; on AMD NPT, host NPT `WB` combines with guest PAT `WB` -> `WB`; on ARM64 EL2, Stage-2 `Normal Inner/Outer WB`.
   - `VIRTIO_GPU_MAP_CACHE_WC` (`3`): required when mapping non-coherent GPU BAR/VRAM or WC staging allocations. Effective memory type MUST be `WC` (never `WB`, which causes cache-coherency corruption or MCEs on x86-64!). On Intel EPT, either program `EPT_MT_WC | EPT_IPAT` (forcing WC regardless of guest PAT) or `EPT_MT_WB` with `IPAT = 0` plus guest WC PAT; forcing `WC` in EPT/NPT when host backing is WC prevents a malicious guest from aliasing host WC memory as guest `WB`!
   - `VIRTIO_GPU_MAP_CACHE_UNCACHED` (`2`): force `UC` in EPT/NPT/Stage-2 (`EPT_MT_UC | EPT_IPAT`, NPT `PCD`, ARM64 Stage-2 `Device-nGnRE`) so a malicious guest cannot promote UC MMIO/GPU memory to `WB`.
   - **Anti-aliasing rule:** A guest MUST NEVER be allowed to map a host `UC` or `WC` page with an effective `WB` cache type (prevents x86 cache-attribute aliasing machine checks).
3. **Mandatory Unmap + Cross-vCPU TLB Shootdown Order (Zero Use-After-Free):**
   When handling `VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB`, PCI device reset (`device_status = 0`), or VM teardown, the hypervisor MUST execute these steps in strict order:
   1. **Lock & mark unmapping:** Remove `[offset, offset + mapped_len)` from the VM's active SHM map (preventing concurrent remap of the same GPA range).
   2. **Clear nested PTEs:** Clear every EPT / NPT / Stage-2 leaf entry covering `[shm_gpa_base + offset, shm_gpa_base + offset + mapped_len)` to non-present (`0`) using atomic stores.
   3. **Cross-vCPU TLB shootdown & quiescent barrier:**
      - **Intel VMX (EPT):** Issue single-context `INVEPT` (type 1, VM's `EPTP`) on every physical CPU that has run any vCPU of this VM (kicking any currently running vCPU out of guest mode via IPI / `VCPU_CTL_KICK` and awaiting completion barrier).
      - **AMD SVM (NPT):** Mark every vCPU's VMCB `tlb_control = SVM_TLB_CTRL_FLUSH_ASID` (`3`) (or `FLUSH_ALL`), kick any currently running vCPU out of `VMRUN`, and wait until all vCPUs have exited guest mode or executed the ASID flush before proceeding.
      - **ARM64 EL2 (Stage-2):** Execute `DSB ISHST`, `TLBI IPAS2E1IS` over the unmapped IPA range (or `TLBI VMALLS12E1IS` for bulk teardown), `DSB ISH`, `TLBI VMALLE1IS` (if combined stage-1/2 caching applies), `DSB ISH`, `ISB`.
   4. **Complete guest response & recycle backing:** ONLY after step 3 confirms zero vCPUs retain stale translations may the VMM return `VIRTIO_GPU_RESP_OK_NODATA` for `RESOURCE_UNMAP_BLOB` and release/recycle the host physical or GPU backing pages.
4. **Unmapped SHM aperture faults:**
   - Any guest access landing inside BAR4/5 (`[shm_gpa_base, shm_gpa_base + shm_bar_len)`) that is not backed by an active mapped blob triggers an EPT/NPT/Stage-2 fault exiting to the VMM; the VMM MUST emulate it safely (reads return `0xFFFF_FFFF_FFFF_FFFF`, writes are dropped) and MUST NOT panic or map unowned pages.
5. **Snapshot/freeze restriction:**
   - `HypervisorBackend::freeze` (`os/vmm/src/lib.rs`) for CoW microVM snapshots MUST refuse or quiesce VMs with live host-visible GPU SHM mappings (`RESOURCE_MAP_BLOB` active) or active host GPU contexts, because host GPU memory handles and EPT/NPT SHM mappings are non-transferable across snapshot clones.

### 6.4 Per-VM Isolation & Bounded Resource Limits

1. **Strict per-VM namespace isolation:**
   - Every `ctx_id`, `resource_id`, `blob_id`, `scanout_id`, SHM offset range, and `(ctx_id, ring_idx)` fence timeline is strictly scoped to a single VM instance.
   - Each Linux microVM's Venus contexts bind to isolated per-VM GPU VA spaces, command channels, and fence domains inside `os/gpu_exec`. A GPU fault, page fault, infinite shader loop, or OOM inside one microVM MUST reset only that VM's GPU context(s), signal pending guest fences with failure (or assert `DEVICE_NEEDS_RESET`), and NEVER disturb MakepadOS display scanout, host apps, or peer microVMs.
2. **Bounded queues and quotas (DoS prevention):** `[PROVISIONAL]`

| Resource / Parameter | Recommended Default Cap | Error on Exceedance |
|---|---:|---|
| Virtqueue ring size (`queue_size`) | `256` (max `1024`) | Clamp offered `queue_size` |
| Descriptors per chain (direct or indirect) | `<= queue_size` (max `1024`) | `DEVICE_NEEDS_RESET` |
| `nr_entries` per `ATTACH_BACKING` / `CREATE_BLOB` | `<= 65536` | `ERR_INVALID_PARAMETER` / `ERR_OUT_OF_MEMORY` |
| `SUBMIT_3D.size` per command | `<= 4 MiB` | `ERR_INVALID_PARAMETER` |
| Live contexts (`ctx_id`) per VM | `<= 256` | `ERR_OUT_OF_MEMORY` |
| Live resources (`resource_id`) per VM | `<= 65536` | `ERR_OUT_OF_MEMORY` |
| Pending fenced commands per `(ctx_id, ring_idx)` | `<= 1024` | Backpressure / `ERR_OUT_OF_MEMORY` |
| Total host backing + SHM mapped bytes per VM | Configurable per VM policy (e.g., `<= 4 GiB`) | `ERR_OUT_OF_MEMORY` |
| Maximum 2D/scanout dimensions | `<= 16384 × 16384` | `ERR_INVALID_PARAMETER` |

---

## Open Unknowns & Active RE Frontier

- [PROVISIONAL] MakepadOS `os/vmm/src/boot_linux.rs` currently emits an empty ACPI DSDT and `os/vmm/src/pci.rs` models only the `00:00.0` host bridge; Stage-B PCI bring-up must confirm the exact ACPI `PCI0` `_CRS` 32-bit/64-bit window encoding and PCI IRQ routing (`_PRT` vs. MSI-X-only) required by our target Linux kernel builds.
- [PROVISIONAL] `os/abi/src/hv.rs` currently exposes static RAM slots (`HV_MAX_MEM_SLOTS = 16`) without a dynamic per-range EPT/NPT/Stage-2 SHM map/unmap + cross-vCPU TLB shootdown PAL call (`vm_map_shm` / `vm_unmap_shm`); the exact PAL ABI extension and Intel EPT `IPAT`/WC encoding must be verified on real AMD SVM, Intel VMX, and Apple Silicon EL2 hardware.
- [UNKNOWN] Upstream Linux guest support for `VIRTIO_GPU_F_BLOB_ALIGNMENT` (feature bit 5) and `virtio_gpu_config.blob_alignment` varies by guest kernel version; verify on our target Devhub Linux kernel whether bit 5 is negotiated or whether 16 KiB Apple Silicon hosts must enforce page-aligned `RESOURCE_MAP_BLOB` offsets via `ERR_INVALID_PARAMETER` fallback.
- [UNKNOWN] Exact `VIRTIO_GPU_CAPSET_VENUS` (`capset_id = 4`) `capset_data` field layout and Venus `SUBMIT_3D` command framing are tracked separately in `vmm.venus-wire` (`os/docs/hw/vmm/venus-wire.md`) and must be verified end-to-end against upstream Mesa `venus` ICD during Stage-B integration.

## Revision Log

- 2026-12-13 · r1 · Initial clean-room Stage-A specification of `virtio-gpu` over modern VirtIO PCI (`0x1AF4:0x1050`), MSI-X, split virtqueues, per-ring fences, complete 2D/3D/capset/blob/cursor wire layouts, and MakepadOS EPT/NPT SHM TLB shootdown and isolation invariants.
