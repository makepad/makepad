---
doc_id: vmm.venus-wire
platform: vmm
last_verified: 2026-12-13
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "venus-protocol v1.1.3 (vk.xml 1.4.357), Mesa libvulkan_virtio cad5ef5"
applies_to: "MakepadOS paravirtualized virtio-gpu Venus renderer (os/vm/virtio_gpu_venus -> os/gpu_exec)"
---

# Venus Vulkan Wire Protocol Specification

[COMMUNITY-RE] This specification documents the binary wire protocol spoken by upstream Mesa's `libvulkan_virtio.so` (Venus Vulkan ICD) over `virtio-gpu` (`VIRTIO_GPU_CAPSET_VENUS`, capset ID `4`), pinned against `venus-protocol` `v1.1.3` (`vk.xml` `1.4.357`) and Mesa `cad5ef5`. It is an implementation-level Stage-A factual reference for building a clean-room Rust host decoder in `os/vm/virtio_gpu_venus` targeting MakepadOS's isolated per-VM executor `os/gpu_exec` (see companion transport spec `os/docs/hw/vmm/virtio-gpu-pci.md`).

All multi-byte integers and IEEE-754 floats on the wire are **little-endian**. Every command stream (CS) and reply stream read/write advances by a **multiple of 4 bytes**. The host owns the physical GPU exclusively; guest-chosen object IDs (`vn_object_id`) and ring IDs (`u64`) are opaque keys in per-VM tables and are never interpreted as host pointers.

---

## 1. Venus Capset Payload (`VIRTIO_GPU_CAPSET_VENUS`, ID 4)

### 1.1 Virtio-GPU Prerequisites Checked by Mesa

[COMMUNITY-RE] Before issuing `VIRTIO_GPU_CMD_GET_CAPSET_INFO` / `VIRTIO_GPU_CMD_GET_CAPSET` for Venus, `libvulkan_virtio.so` opens a `virtio_gpu` DRM render node (PCI `1af4:1050` or platform bus, DRM driver `"virtio_gpu"` major `0`) and requires these `DRM_IOCTL_VIRTGPU_GETPARAM` capabilities to be non-zero:

| Kernel param | Requirement | Meaning |
|---|---|---|
| `VIRTGPU_PARAM_3D_FEATURES` | Required (`1`) | 3D/virgl command path active (`VIRTIO_GPU_F_VIRGL`) |
| `VIRTGPU_PARAM_CAPSET_QUERY_FIX` | Required (`1`) | Accurate capset sizing and query behavior |
| `VIRTGPU_PARAM_RESOURCE_BLOB` | Required (`1`) | `VIRTIO_GPU_F_RESOURCE_BLOB` enabled |
| `VIRTGPU_PARAM_CONTEXT_INIT` | Required (`1`) | `VIRTIO_GPU_F_CONTEXT_INIT` enabled |
| `VIRTGPU_PARAM_HOST_VISIBLE` or `VIRTGPU_PARAM_GUEST_VRAM` | One required (`1`) | Host-visible PCI SHM aperture (`VIRTGPU_BLOB_MEM_HOST3D`) or dedicated guest-VRAM blob heap (`VIRTGPU_BLOB_MEM_GUEST_VRAM`) |
| `VIRTGPU_PARAM_BLOB_ALIGNMENT` | Optional (power of 2, default `1`) | Queried only when `HOST_VISIBLE` is set; rounds blob allocation sizes up (e.g., `16384` on 16 KiB-page hosts) |
| `VIRTGPU_PARAM_CROSS_DEVICE` | Optional (`0` or `1`) | Enables `VIRTGPU_BLOB_FLAG_USE_CROSS_DEVICE` on DMA-BUF exports |

After reading capset `4` (`capset_version = 0`), Mesa initializes the virtio-gpu 3D context (`DRM_IOCTL_VIRTGPU_CONTEXT_INIT`) with three parameters:

| Context init param | Value | Notes |
|---|---|---|
| `VIRTGPU_CONTEXT_PARAM_CAPSET_ID` | `4` (`VIRTIO_GPU_CAPSET_VENUS`) | Selects Venus context handler |
| `VIRTGPU_CONTEXT_PARAM_NUM_RINGS` | `64` | Maximum concurrent fence timelines (`ring_idx` `0..=63`) |
| `VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK` | `0` | Disables DRM poll events on fence signal |

### 1.2 Capset Wire Structure (`virgl_renderer_capset_venus`, 160 Bytes)

[COMMUNITY-RE] Queried via `capset_id = 4`, `capset_version = 0`. Total size is **160 bytes (`0xA0`)**. There is no `vk_ext_command_serialization_str_size` field in the canonical wire layout.

| Byte offset | Width | Type | Field | Required / Pinned Value for Modern Mesa |
|---:|---:|---|---|---|
| `0x00` | 4 | `u32` | `wire_format_version` | **Must be `1`**. Mesa rejects `0` or any value `!= vn_info_wire_format_version()` (`1`). |
| `0x04` | 4 | `u32` | `vk_xml_version` | Packed Vulkan API version `(major << 22) \| (minor << 12) \| patch`. **Minimum: `0x0040_1000` (1.1.0)**. `venus-protocol v1.1.3` maximum: `0x0040_4165` (1.4.357). Mesa clamps its internal protocol version to `min(capset.vk_xml_version, driver.vk_xml_version)`. |
| `0x08` | 4 | `u32` | `vk_ext_command_serialization_spec_version` | `1` (extension `#384` spec version). |
| `0x0C` | 4 | `u32` | `vk_mesa_venus_protocol_spec_version` | `1..=4` (extension `#385` spec version). `1` = base ring/transport; `2` = adds `VkRingPriorityInfoMESA`; `3` = adds `vkCopyImageToMemoryMESA`/`vkCopyMemoryToImageMESA` (required if advertising Vulkan 1.4, otherwise Mesa clamps advertised API to 1.3); `4` = adds descriptor-heap MESA commands. |
| `0x10` | 4 | `u32` | `supports_blob_id_0` | **Must be `1`**. Mesa asserts non-zero and creates all ring, command-stream, and reply shmems using `VIRTGPU_BLOB_MEM_HOST3D`, `VIRTGPU_BLOB_FLAG_USE_MAPPABLE`, `blob_id = 0`. |
| `0x14` | 128 | `[u32; 32]` | `vk_extension_mask1` | Bitset for Vulkan extension numbers `1..=1023`. Extension `N` maps to word `N / 32`, bit `N % 32` (`mask[N >> 5] & (1 << (N & 31))`). **Bit 0 (`mask[0] & 1`)** is the validity flag: when `1`, Mesa gates extension `pNext` serialization on the bitset; when `0`, Mesa assumes all protocol extensions are supported. |
| `0x94` | 4 | `u32` | `allow_vk_wait_syncs` | **Must be `1`**. Mesa asserts non-zero (permits host-blocking sync waits when needed). |
| `0x98` | 4 | `u32` | `supports_multiple_timelines` | **Must be `1`**. Mesa asserts non-zero; `ring_idx = 0` is the CPU completion timeline, and `ring_idx = 1..=63` bind individually to `VkQueue` objects via `VkDeviceQueueTimelineInfoMESA`. |
| `0x9C` | 4 | `u32` | `use_guest_vram` | `0` = standard `HOST3D` host-managed memory (`vkAllocateMemory` first, lazy `RESOURCE_CREATE_BLOB(blob_id = mem_id)` on `vkMapMemory`/`vkMapMemory2`). `1` = guest allocates blobs first from the dedicated host-visible SHM aperture and attaches them via `VkImportMemoryResourceInfoMESA { resourceId }` in `vkAllocateMemory`. |

### 1.3 Key `vk_extension_mask1` Bit Coordinates

[COMMUNITY-RE] If `vk_extension_mask1[0] & 1 == 1`, set the bits for every extension whose structs or commands the renderer parses. For a minimal Vulkan 1.1 bring-up profile reporting zero optional device extensions, setting bit 0 (`0x1`) plus the two Venus protocol extensions (and any promoted 1.1 extension bit if desired) prevents Mesa from chaining unrecognized extension structs into `pNext`.

| Extension | Number `N` | Word (`N / 32`) | Bit (`N % 32`) | Spec Version (`v1.1.3`) |
|---|---:|---:|---:|---:|
| Validity sentinel | 0 | 0 | 0 | — |
| `VK_KHR_get_physical_device_properties2` | 60 | 1 | 28 | 2 |
| `VK_KHR_maintenance1` | 70 | 2 | 6 | 2 |
| `VK_KHR_external_memory_fd` | 75 | 2 | 11 | 1 |
| `VK_KHR_external_semaphore_fd` | 80 | 2 | 16 | 1 |
| `VK_KHR_create_renderpass2` | 110 | 3 | 14 | 1 |
| `VK_KHR_external_fence_fd` | 116 | 3 | 20 | 1 |
| `VK_KHR_maintenance2` | 118 | 3 | 22 | 1 |
| `VK_EXT_external_memory_dma_buf` | 126 | 3 | 30 | 1 |
| `VK_KHR_dedicated_allocation` | 128 | 4 | 0 | 3 |
| `VK_KHR_storage_buffer_storage_class` | 132 | 4 | 4 | 1 |
| `VK_KHR_get_memory_requirements2` | 147 | 4 | 19 | 1 |
| `VK_KHR_bind_memory2` | 158 | 4 | 30 | 1 |
| `VK_KHR_maintenance3` | 169 | 5 | 9 | 1 |
| `VK_KHR_timeline_semaphore` | 208 | 6 | 16 | 2 |
| `VK_KHR_map_memory2` | 272 | 8 | 16 | 1 |
| `VK_KHR_synchronization2` | 315 | 9 | 27 | 1 |
| `VK_KHR_copy_commands2` | 338 | 10 | 18 | 1 |
| `VK_EXT_command_serialization` | 384 | 12 | 0 | 1 |
| `VK_MESA_venus_protocol` | 385 | 12 | 1 | 4 |

---

## 2. Command Stream (CS) Wire Encoding Rules (`VK_EXT_command_serialization`)

### 2.1 Packet Framing (Request and Reply)

[COMMUNITY-RE] A command stream is a tightly packed sequence of variable-length command packets. Neither request packets nor reply packets carry an explicit byte-length header; packet boundaries are determined strictly by decoding every field of `VkCommandTypeEXT`.

**Request Packet (Guest -> Host):**

| Word (DW) | Byte offset | Type | Field |
|---:|---:|---|---|
| 0 | `+0x00` | `i32` (`u32`) | `cmd_type` (`VkCommandTypeEXT`) |
| 1 | `+0x04` | `u32` | `cmd_flags` (`VkCommandFlagsEXT`): bit 0 (`0x0000_0001`) = `VK_COMMAND_GENERATE_REPLY_BIT_EXT`; bits `31:1` = `0` |
| 2..N | `+0x08..` | variable | Command parameters serialized in Vulkan prototype declaration order |

**Reply Packet (Host -> Guest, written to active reply stream only when `cmd_flags & 1 != 0` and decoder is non-fatal):**

| Word (DW) | Byte offset | Type | Field |
|---:|---:|---|---|
| 0 | `+0x00` | `i32` (`u32`) | Echoed `cmd_type` (`VkCommandTypeEXT`) |
| 1..N | `+0x04..` | variable | Return value (if non-void, e.g., `VkResult` as `i32`), followed by every non-`const` pointer/array (`var_out`) parameter in declaration order |

### 2.2 Primitive, Scalar, and Packed Array Rules

[COMMUNITY-RE] Every individual wire write/read enforces `wire_size % 4 == 0`:

| Type Category | Wire Width | Encoding Rule |
|---|---:|---|
| `uint8_t`, `char` (single scalar) | 4 B | Value in byte 0; bytes `1..3` are unspecified padding |
| `uint16_t` (single scalar) | 4 B | Little-endian value in bytes `0..1`; bytes `2..3` are unspecified padding |
| `uint32_t`, `int32_t`, `float`, `VkBool32`, `VkFlags`, 32-bit enums | 4 B | Little-endian 32-bit word (`float` as raw IEEE-754 `u32` bits; enums as `i32`) |
| `uint64_t`, `int64_t`, `double`, `VkDeviceSize`, `VkFlags64`, 64-bit enums | 8 B | Little-endian 64-bit word (`double` as raw IEEE-754 `u64` bits) |
| `size_t` | 8 B | **Always widened to `uint64_t`** (independent of 32-bit vs 64-bit guest/host ABI) |
| Vulkan handle (dispatchable or non-dispatchable) | 8 B | `uint64_t` `vn_object_id`; `0` represents `VK_NULL_HANDLE` / `NULL` |
| Packed scalar array (`u8[N]`, `u16[N]`, `char[N]`) or `void*` blob (`N` bytes) | `(N * elem + 3) & !3` | Elements packed contiguously with **no per-element padding**; single tail pad of `0..3` bytes at the end of the array to reach a 4-byte multiple |

### 2.3 Pointers, Dynamic Arrays, Strings, Static Arrays, and `pAllocator`

[COMMUNITY-RE] All pointer and array constructs carry a leading **8-byte `uint64_t`** count/presence prefix:

1. **Simple (non-array) pointer (`T*`):**
   - `u64` presence (`0` = `NULL`, `1` = non-`NULL`). If non-zero, immediately followed by the serialized `T`.
   - For non-optional pointers, receiving `0` on the host decoder sets fatal error.
2. **Dynamic array (`T*` with XML `len` expression `L`):**
   - `u64` `array_size`: `0` when the pointer is `NULL` (or `L == 0`); otherwise `L`, followed by `L` serialized `T` elements (with a single 4-byte tail pad for sub-4-byte scalar/blob elements).
   - Decoder validates `array_size == L` when non-zero (and for non-optional arrays even when `0`, verifying `L == 0`), setting fatal error on mismatch.
   - Because `0` encodes both `NULL` and an empty array, the wire format does not distinguish `NULL` from a non-`NULL` zero-length pointer.
3. **Null-terminated C string (`const char*`):**
   - `u64` `string_size`: `0` if `NULL`; otherwise `strlen(s) + 1` (includes trailing NUL byte), followed by `string_size` bytes padded to `((string_size + 3) & !3)`.
   - Decoder rejects `string_size == 0` when non-NULL and forces the final byte `buf[string_size - 1] = 0`.
4. **Array of C strings (`const char* const*` with count `C`):**
   - Outer `u64(C)` (or `0` if pointer is `NULL`), followed by `C` C-strings, each with its own `u64(strlen + 1)` + 4-byte-padded bytes.
5. **Fixed-size (static) arrays (`T[N]` inside a struct):**
   - **Always prefixed by `u64(N)`** on the wire, followed by `N` elements (padded once at the end for sub-4-byte scalars). Decoder validates the prefix equals `N`.
   - **API-constant static string/array rule (`wa_require_static_len`):** Any static array whose dimension is a Vulkan API constant (`VK_MAX_PHYSICAL_DEVICE_NAME_SIZE = 256`, `VK_MAX_EXTENSION_NAME_SIZE = 256`, `VK_UUID_SIZE = 16`, `VK_LUID_SIZE = 8`, `VK_MAX_MEMORY_TYPES = 32`, `VK_MAX_MEMORY_HEAPS = 16`, `VK_MAX_DEVICE_GROUP_SIZE = 32`, `VK_MAX_DRIVER_NAME_SIZE = 256`, `VK_MAX_DRIVER_INFO_SIZE = 256`) **always** serializes the full static dimension `N` (even for `char[256]`, never truncated to `strlen + 1`).
6. **Non-serializable optional pointers (`const VkAllocationCallbacks* pAllocator`):**
   - `VkAllocationCallbacks` contains host function pointers and is never serialized, **but its simple-pointer presence slot (`u64`) is still present on the wire** in every command that takes `pAllocator`.
   - Guest always writes `0u64`. Any non-zero `u64` in a `pAllocator` slot **must** trigger a fatal decoder error.

### 2.4 Structs, Recursive `pNext` Chains, Ignorable Fields, and Unions

[COMMUNITY-RE]

#### Structs and `pNext` Chain Depth-First (Tail-First) Order

Structs without `sType`/`pNext` serialize their members sequentially in Vulkan declaration order. (Structs whose dynamic array length follows the pointer in C — e.g. `VkHostAddressRangeEXT` — reorder the length field ahead of the array; none of the Section 4 bring-up structs require reordering.)

**CRITICAL — `pNext` chains are serialized depth-first (tail-before-self):**

For a chained struct `S` with `sType` and `pNext`:
1. Encode `S.sType` (`i32`, 4 bytes).
2. Encode `S.pNext` chain recursively:
   - Walk `pNext` until finding a supported serializable struct `N` (or `NULL`).
   - If `NULL`: emit `0u64` (8 bytes) and return.
   - If `N` is found:
     1. Emit `1u64` (simple pointer present, 8 bytes).
     2. Emit `N.sType` (`i32`, 4 bytes).
     3. **Recurse first** into `N.pNext` (all remaining chain links down to the `0u64` terminator).
     4. **Then** emit `N._self` (all members of `N` after `sType` and `pNext`).
3. Finally, emit `S._self` (all members of `S` after `sType` and `pNext`).

**Worked example (`A -> B -> C -> NULL`):**
```text
Wire order:
  A.sType (i32)
  1u64, B.sType (i32)
  1u64, C.sType (i32)
  0u64                 <-- chain terminator
  C._self              <-- tail node body FIRST
  B._self              <-- middle node body SECOND
  A._self              <-- root struct body LAST
```

A decoder reading `S` reads `sType`, calls `decode_pnext()` recursively (which reads `ptr: u64`; if `1`, reads `child_sType: i32`, recurses `decode_pnext()` to obtain `child.pNext`, then decodes `child._self` by `child_sType`), and finally decodes `S._self`. Unknown or unsupported `sType` values in a `pNext` chain are **fatal** on the host decoder.

#### Conditionally Ignored Struct Members (`IGNORABLE_LIST`)

Three core bring-up structs conditionally suppress a dynamic array pointer (encoding `0u64` with zero elements regardless of the guest pointer value) when its controlling condition is false:

| Struct | Member | Encoded Only When | Otherwise on Wire |
|---|---|---|---|
| `VkBufferCreateInfo` | `pQueueFamilyIndices` | `sharingMode == VK_SHARING_MODE_CONCURRENT` (`1`) | `0u64` |
| `VkImageCreateInfo` | `pQueueFamilyIndices` | `sharingMode == VK_SHARING_MODE_CONCURRENT` (`1`) | `0u64` |
| `VkFramebufferCreateInfo` | `pAttachments` | `(flags & VK_FRAMEBUFFER_CREATE_IMAGELESS_BIT) == 0` | `0u64` |

*(Note: `queueFamilyIndexCount` / `attachmentCount` itself is still serialized as a `u32` scalar; only the array pointer writes `0u64` when the condition is false.)*

#### Unions (`VkClearValue` and `VkClearColorValue`)

A union writes a 4-byte tag (`u32` or selector enum) followed by the selected member. Unions without an explicit XML selector use fixed default tags (`UNION_DEFAULT_TAGS`):

| Union | Default Wire Tag (`u32`) | Selected Member | Exact Wire Layout (Bytes) |
|---|---:|---|---|
| `VkClearColorValue` | `2` | `uint32: uint32_t[4]` | `u32(2)` + `u64(4)` + `[u32; 4]` = **28 bytes** |
| `VkClearValue` | `0` | `color: VkClearColorValue` | `u32(0)` + `VkClearColorValue` (`u32(2)` + `u64(4)` + `[u32; 4]`) = **32 bytes** |

Because `VkClearValue` always uses tag `0` -> `VkClearColorValue` tag `2`, depth/stencil clear values (`VkClearDepthStencilValue { depth: f32, stencil: u32 }`) travel as raw bit-patterns inside `uint32[0]` (`depth.to_bits()`) and `uint32[1]` (`stencil`), with `uint32[2..4]` ignored.

### 2.5 `PARTIAL` Serialization of Output Parameters in Requests

[COMMUNITY-RE] For any non-`const` pointer parameter (`var_out`) in a **request** packet, guest memory is treated as uninitialized except for:
1. A scalar pointer referenced as a `len` parameter for another array (in/out count, e.g., `pPhysicalDeviceCount` in `vkEnumeratePhysicalDevices`) — treated as **VALID** (fully encoded as `u64` presence + `u32` value when non-NULL).
2. Struct `sType` and `pNext` chains — encoded via `_partial` so the host knows which `pNext` output structs to populate.
3. Object handles (including output handle pointers on `vkCreate*`/`vkAllocate*`) — treated as **PARTIAL**; guest writes its pre-assigned non-zero `vn_object_id` (`u64`) in the request (or `0` for `VkPhysicalDeviceGroupProperties::physicalDevices` query).
4. Pure scalar/blob output pointers (not a length variable, not a handle, not a struct) — treated as **INVALID**:
   - Simple output pointer (e.g., `pApiVersion` in `vkEnumerateInstanceVersion`, `pValue` in `vkGetSemaphoreCounterValue`): emits **only** the `u64` presence flag (`0` or `1`), no payload.
   - Dynamic output array/blob pointer (e.g., `pData` in `vkCopyImageToMemoryMESA`): emits **only** `u64(ptr ? len : 0)`, no payload.
   - Non-pointer scalar or static scalar array inside a `_partial` struct: **omitted completely (0 bytes)**.

**CRITICAL — Static Arrays of Structs Inside `_partial` Structs:**
Because struct-typed fields have `PARTIAL` validity (not `INVALID`), a fixed-size array of structs inside a `_partial` output struct **still emits its `u64(N)` static array length prefix** even when each element's `_partial` body is 0 bytes!

| Output Struct (`_partial` in Request) | Exact Bytes Emitted in Request (after outer pointer `1u64`) |
|---|---|
| `VkPhysicalDeviceProperties_partial` | **0 bytes** |
| `VkPhysicalDeviceProperties2_partial` | `sType (i32)` + `pNext_partial` + `0 B` (`properties_partial`) |
| `VkPhysicalDeviceFeatures_partial` | **0 bytes** |
| `VkPhysicalDeviceFeatures2_partial` | `sType (i32)` + `pNext_partial` + `0 B` (`features_partial`) |
| `VkQueueFamilyProperties_partial` | **0 bytes** |
| `VkQueueFamilyProperties2_partial` | `sType (i32)` + `pNext_partial` + `0 B` |
| `VkPhysicalDeviceMemoryProperties_partial` | **16 bytes**: `u64(32)` (`memoryTypes` len) + `u64(16)` (`memoryHeaps` len) |
| `VkPhysicalDeviceMemoryProperties2_partial` | `sType (i32)` + `pNext_partial` + **16 bytes** (`u64(32)`, `u64(16)`) |
| `VkExtensionProperties_partial` | **0 bytes** |
| `VkFormatProperties_partial` | **0 bytes** |
| `VkFormatProperties2_partial` | `sType (i32)` + `pNext_partial` + `0 B` |
| `VkImageFormatProperties_partial` | **0 bytes** |
| `VkImageFormatProperties2_partial` | `sType (i32)` + `pNext_partial` + `0 B` |
| `VkPhysicalDeviceGroupProperties_partial` | `sType (i32)` + `pNext_partial` + `u64(32)` + `32 × u64` (`physicalDevices` handle IDs, all `0` on query) = **264 B** + `pNext_partial` |
| `VkMemoryRequirements_partial` | **0 bytes** |
| `VkMemoryRequirements2_partial` | `sType (i32)` + `pNext_partial` + `0 B` (when chaining `VkMemoryDedicatedRequirements`, adds `1u64` + `i32(1000127000)` + `0u64`) |
| `VkMemoryResourcePropertiesMESA_partial` | `sType (i32)` + `pNext_partial` (when chaining `VkMemoryResourceAllocationSizePropertiesMESA`, adds `1u64` + `i32(1000384003)` + `0u64`) |

In **reply** packets, every `var_out` parameter and all its struct members are **VALID** and serialized in full (with `pNext` chains matching the request).

### 2.6 Error Handling and Fatal-Stream Semantics

[COMMUNITY-RE] The host CS decoder maintains a sticky `fatal` flag per ring/context. Any of the following sets `fatal = true`:
- Unknown or unsupported `VkCommandTypeEXT` (including `cmd_type >= 350`).
- Stream underrun (fewer bytes remaining than required by the field being decoded).
- Non-NULL `pAllocator` (`u64 != 0`) or non-NULL unserializable field.
- Mismatched `sType`, unknown `sType` in a `pNext` chain, invalid union tag, or mismatched `array_size` prefix.
- Missing required non-optional pointer (`0u64`), `string_size == 0` on a non-NULL C string, or `0` dispatch handle (`instance`/`physicalDevice`/`device`/`queue`/`commandBuffer`) on a command whose first parameter is a required dispatchable handle.
- Reply stream overflow (encoded reply exceeds active reply stream `size`).
- An asynchronous command (`VK_COMMAND_GENERATE_REPLY_BIT_EXT == 0`) whose execution produces `VK_ERROR_DEVICE_LOST` (or host GPU context loss/timeout).

When `fatal` is set:
1. Do **not** write a reply for the failing command; stop decoding further commands on that ring.
2. Atomically set `VK_RING_STATUS_FATAL_BIT_MESA` (`0x2`) in the ring's shared `status` word with `Release`/`SeqCst` ordering.
3. Mesa observes `FATAL_BIT` on its next ring submit or relax wait and aborts/reports device loss. On MakepadOS, fault isolation destroys/quarantines only that VM's `os/gpu_exec::GpuWorker` context.

---

## 3. Venus Ring Buffer, Atomics & Transport Control Commands (`VK_MESA_venus_protocol`)

### 3.1 Shared-Memory Ring Layout & Atomics

[COMMUNITY-RE] A Venus ring is a single-producer (guest), single-consumer (host) circular byte buffer backed by a host-visible `RESOURCE_CREATE_BLOB` shmem (`blob_id = 0`, `VIRTGPU_BLOB_MEM_HOST3D`, `VIRTGPU_BLOB_FLAG_USE_MAPPABLE`). Mesa's canonical layout places each atomic control word on its own 64-byte cache line:

| Default Offset | Size | Alignment | Field | Atomic Type & Ordering |
|---:|---:|---:|---|---|
| `0x00` | 4 B (+60 B pad) | 64 B | `head` | `AtomicU32`. Consumer (host) read byte cursor (wrapping `u32`). Host stores `Release` after consuming commands (and writing any replies); guest loads `Acquire`. |
| `0x40` | 4 B (+60 B pad) | 64 B | `tail` | `AtomicU32`. Producer (guest) write byte cursor (wrapping `u32`). Guest stores `SeqCst` after copying command bytes into `buffer`; host loads `Acquire` (or `SeqCst` in Dekker idle check). |
| `0x80` | 4 B (+60 B pad) | 64 B | `status` | `AtomicU32`. Bitmask of `VkRingStatusFlagBitsMESA` (below). Guest loads `SeqCst` after storing `tail` and clears bits via `fetch_and(!mask, SeqCst)`; host sets/clears bits with `SeqCst` atomic RMW. |
| `0xC0` | `bufferSize` | 64 B | `buffer` | Circular command byte ring. `bufferSize` **must** be a non-zero power of two; ring index is `cursor & (bufferSize - 1)`. Commands may wrap across the end of `buffer` back to offset `0`. |
| `0xC0 + bufferSize` | `extraSize` | 4 B | `extra` | Optional shared region for `vkWriteRingExtraMESA` (Mesa allocates `4` bytes). |

**Host validation requirement:** Always use the offsets from `VkRingCreateInfoMESA` (`headOffset`, `tailOffset`, `statusOffset`, `bufferOffset`, `bufferSize`, `extraOffset`, `extraSize`) rather than hardcoding `0x00`/`0x40`/`0x80`/`0xC0`. Verify all regions lie within `[offset, offset + size]` of the shmem resource, offsets are 4-byte aligned, `bufferSize` is a non-zero power of two, and `head`/`tail`/`status` do not overlap `buffer` or each other.

**Mesa ring sizing defaults:**
- **Primary instance ring:** `bufferSize = 128 KiB` (`131072`), `extraSize = 4`, `direct_order = 4` (commands `<= 8 KiB` written inline into the ring; larger commands uploaded to CS shmem and submitted via `vkExecuteCommandStreamsMESA`), `idleTimeout = 1_000_000` ns (1 ms).
- **Per-thread TLS rings** (created dynamically unless `VN_PERF=no_multi_ring`): `bufferSize = 16 KiB` (`16384`), `extraSize = 4`, `direct_order = 0` (inline up to 16 KiB). Host must support multiple concurrent rings per VM context keyed by guest-assigned `ring: u64`.

**`VkRingStatusFlagBitsMESA` Bit Definitions:**

| Bit | Mask | Constant | Semantics |
|---:|---|---|---|
| — | `0x0000_0000` | `VK_RING_STATUS_NONE_MESA` | Active, healthy, non-idle |
| 0 | `0x0000_0001` | `VK_RING_STATUS_IDLE_BIT_MESA` | Set by host before parking/sleeping when `head == tail`; cleared by host upon wakeup. Guest checks this bit after `tail.store(SeqCst)` to decide whether to kick via `vkNotifyRingMESA`. |
| 1 | `0x0000_0002` | `VK_RING_STATUS_FATAL_BIT_MESA` | Set by host on unrecoverable protocol error or GPU context loss. Sticky until ring destruction. |
| 2 | `0x0000_0004` | `VK_RING_STATUS_ALIVE_BIT_MESA` | Watchdog heartbeat. While a ring exists and `VkRingMonitorInfoMESA` was chained (Mesa sets `maxReportingPeriodMicroseconds = 3_000_000`, i.e. 3 s), the host periodically sets bit 2 (`fetch_or(0x4, Release)`). Guest waiting threads clear bit 2 and abort if it is not re-set within ~3.5 s. |

### 3.2 Ring Wrapping Arithmetic, Idle/Kick Protocol, and Two-Channel Sync

[COMMUNITY-RE]

1. **Wrapping byte cursors (`seqno`):**
   - `head` and `tail` are monotonically incrementing `u32` byte counts that wrap modulo `2^32`.
   - Available unread bytes: `avail = tail.wrapping_sub(head)`. If `avail > buffer_size`, the guest violated ring capacity (fatal).
   - A ring submission's `ring_seqno` is the `tail` value immediately after writing that submission's bytes. The guest considers `ring_seqno` complete once `head` has reached or passed `ring_seqno` in modular `u32` order.
   - Replies to commands with `VK_COMMAND_GENERATE_REPLY_BIT_EXT` **must** be fully written and visible in the reply shmem **before** advancing `head` past those commands (`head.store(new_head, Release)`).
2. **Dekker idle/notify handshake (prevents lost wakeups):**
   - **Guest submit:** copy bytes -> `tail.store(new_tail, SeqCst)` -> `st = status.load(SeqCst)` -> if `st & FATAL != 0` abort; if `st & IDLE != 0` (rate-limited to at most once per `idleTimeout` = 1 ms), send `vkNotifyRingMESA(ring_id, new_tail, 0)` over `virtio-gpu` `controlq` `SUBMIT_3D` (`ring_idx = 0`).
   - **Host consumer loop:** poll until `head == tail` (optionally spinning briefly up to `idleTimeout`) -> set `status.fetch_or(IDLE, SeqCst)` -> re-read `tail = tail.load(SeqCst)` -> if `tail != head`, clear `status.fetch_and(!IDLE, SeqCst)` and resume draining -> otherwise sleep until kicked by `vkNotifyRingMESA` (while waking periodically `< maxReportingPeriodMicroseconds` to refresh `ALIVE_BIT`).
3. **Two-channel transport split (`controlq` `SUBMIT_3D` vs Ring):**
   - **Channel A — `virtio-gpu` `controlq` (`VIRTIO_GPU_CMD_SUBMIT_3D`):** Carries `vkCreateRingMESA`, `vkDestroyRingMESA` (synchronous with virtio-gpu fence on `ring_idx = 0`), `vkNotifyRingMESA`, `vkWriteRingExtraMESA`, `vkSubmitVirtqueueSeqnoMESA`, and `vkWaitRingSeqnoMESA` (both on `ring_idx = 0` for `RESOURCE_CREATE_BLOB` ordering and on `ring_idx = 1..=63` with virtio-gpu fence/syncobj for `VkQueue` completion).
   - **Channel B — Shared-memory Ring (and indirect CS shmems):** Carries `vkSetReplyCommandStreamMESA`, `vkSeekReplyCommandStreamMESA`, `vkExecuteCommandStreamsMESA`, `vkWaitVirtqueueSeqnoMESA`, `vkGetMemoryResourcePropertiesMESA`, and all Vulkan API commands.
   - **Cross-channel ordering (`controlq -> ring`):** After creating a new shmem or importing a blob via `controlq`, Mesa sends `vkSubmitVirtqueueSeqnoMESA(ring_id, seqno)` on `controlq` (`ring_idx = 0`) and `vkWaitVirtqueueSeqnoMESA(seqno)` on the ring. The ring consumer must block until `controlq` has processed `vkSubmitVirtqueueSeqnoMESA` with `>= seqno` for that ring before referencing the new `resourceId`.
   - **Cross-channel ordering (`ring -> controlq`):** After issuing an async `vkAllocateMemory` or `vkQueueSubmit`/`2` on the ring (yielding `ring_seqno`), Mesa sends `vkWaitRingSeqnoMESA(ring_id, ring_seqno)` on `controlq` (`ring_idx = 0` for blob creation/export, or `ring_idx = queue.ring_idx` for GPU fence signaling). The `controlq` handler waits until `ring_id` has consumed `>= ring_seqno` before creating the blob or arming the `ring_idx` GPU completion fence.

### 3.3 `VK_MESA_venus_protocol` `VkStructureType` Enum Values & Struct Layouts

[COMMUNITY-RE] Extension `#385` (`VK_MESA_venus_protocol`, spec versions `1..4`) defines `VkStructureType` base `1000000000 + (385 - 1) * 1000 = 1000384000`:

| `VkStructureType` Constant | Numeric ID | Extends | Wire Fields (in order) & Size (`pNext = NULL`) |
|---|---:|---|---|
| `VK_STRUCTURE_TYPE_RING_CREATE_INFO_MESA` | `1000384000` | — | `sType:i32`, `pNext`, `flags:u32`, `resourceId:u32`, `offset:u64`, `size:u64`, `idleTimeout:u64`, `headOffset:u64`, `tailOffset:u64`, `statusOffset:u64`, `bufferOffset:u64`, `bufferSize:u64`, `extraOffset:u64`, `extraSize:u64` (**100 B**) |
| `VK_STRUCTURE_TYPE_MEMORY_RESOURCE_PROPERTIES_MESA` | `1000384001` | — | `sType:i32`, `pNext`, `memoryTypeBits:u32` (**16 B**) |
| `VK_STRUCTURE_TYPE_IMPORT_MEMORY_RESOURCE_INFO_MESA` | `1000384002` | `VkMemoryAllocateInfo` | `sType:i32`, `pNext`, `resourceId:u32` (**16 B**) |
| `VK_STRUCTURE_TYPE_MEMORY_RESOURCE_ALLOCATION_SIZE_PROPERTIES_MESA` | `1000384003` | `VkMemoryResourcePropertiesMESA` | `sType:i32`, `pNext`, `allocationSize:u64` (**20 B**) |
| `VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_RESOURCE_INFO_MESA` | `1000384004` | — | `sType:i32`, `pNext`, `semaphore:u64`, `resourceId:u32` (**24 B**) |
| `VK_STRUCTURE_TYPE_DEVICE_QUEUE_TIMELINE_INFO_MESA` | `1000384005` | `VkDeviceQueueInfo2` | `sType:i32`, `pNext`, `ringIdx:u32` (**16 B**) |
| `VK_STRUCTURE_TYPE_RING_MONITOR_INFO_MESA` | `1000384006` | `VkRingCreateInfoMESA` | `sType:i32`, `pNext`, `maxReportingPeriodMicroseconds:u32` (**16 B**) |
| `VK_STRUCTURE_TYPE_RING_PRIORITY_INFO_MESA` | `1000384007` | `VkRingCreateInfoMESA` | `sType:i32`, `pNext`, `priority:i32` (**16 B**, spec v2+) |
| `VK_STRUCTURE_TYPE_COPY_IMAGE_TO_MEMORY_INFO_MESA` | `1000384008` | — | `sType:i32`, `pNext`, `flags:u32`, `srcImage:u64`, `srcImageLayout:i32`, `memoryRowLength:u32`, `memoryImageHeight:u32`, `imageSubresource:VkImageSubresourceLayers`, `imageOffset:VkOffset3D`, `imageExtent:VkExtent3D` (spec v3+) |
| `VK_STRUCTURE_TYPE_MEMORY_TO_IMAGE_COPY_MESA` | `1000384009` | — | `sType:i32`, `pNext`, `dataSize:u64`, `pData:blob[dataSize]`, `memoryRowLength:u32`, `memoryImageHeight:u32`, `imageSubresource:VkImageSubresourceLayers`, `imageOffset:VkOffset3D`, `imageExtent:VkExtent3D` (spec v3+) |
| `VK_STRUCTURE_TYPE_COPY_MEMORY_TO_IMAGE_INFO_MESA` | `1000384010` | — | `sType:i32`, `pNext`, `flags:u32`, `dstImage:u64`, `dstImageLayout:i32`, `regionCount:u32`, `pRegions:VkMemoryToImageCopyMESA[regionCount]` (spec v3+) |

Unchained transport helper structs:
- `VkCommandStreamDescriptionMESA` (**20 B**): `resourceId: u32`, `offset: u64` (`size_t`), `size: u64` (`size_t`).
- `VkCommandStreamDependencyMESA` (**8 B**): `srcCommandStream: u32`, `dstCommandStream: u32`.

### 3.4 Transport & Ring Control Command Table (`VK_MESA_venus_protocol`)

[COMMUNITY-RE] Every command below begins with the 8-byte header `(cmd_type: i32, cmd_flags: u32)`. Replies omit `cmd_flags` and begin with `(cmd_type: i32)` only when `cmd_flags & 1 != 0`.

| ID | Command | Channel | Request Wire Parameters (after 8-byte header) | Reply Wire Payload (after 4-byte `cmd_type`) | Spec / Semantics |
|---:|---|---|---|---|---|
| `178` | `vkSetReplyCommandStreamMESA` | Ring | `pStream: ptr(VkCommandStreamDescriptionMESA)` (`u64(1)` + 20 B) | *(header only)* | v1. Sets active reply shmem `(resourceId, offset, size)` and resets reply write cursor to `0`. |
| `179` | `vkSeekReplyCommandStreamMESA` | Ring | `position: u64` (`size_t`) | *(header only)* | v1. Sets reply write cursor to `position` bytes (4-byte aligned, `<= size`). |
| `180` | `vkExecuteCommandStreamsMESA` | Ring | `streamCount: u32`, `pStreams: arr<streamCount>(VkCommandStreamDescriptionMESA)`, `pReplyPositions: opt arr<streamCount>(u64)`, `dependencyCount: u32`, `pDependencies: arr<dependencyCount>(VkCommandStreamDependencyMESA)`, `flags: u32` | *(header only)* | v1. Executes `streamCount` indirect CS slices from shmem resources; if `pReplyPositions` non-NULL, seeks reply cursor to `pReplyPositions[i]` before stream `i`. Used by Mesa for command buffers and large commands exceeding `direct_size`. |
| `188` | `vkCreateRingMESA` | `controlq` | `ring: u64`, `pCreateInfo: ptr(VkRingCreateInfoMESA)` (chains `VkRingMonitorInfoMESA` and, for spec v2+, `VkRingPriorityInfoMESA` in tail-first `pNext` order) | *(header only)* | v1. Creates and starts ring consumer keyed by guest `ring: u64`. |
| `189` | `vkDestroyRingMESA` | `controlq` | `ring: u64` | *(header only)* | v1. Stops and destroys ring `ring` synchronously before signaling `controlq` fence. |
| `190` | `vkNotifyRingMESA` | `controlq` | `ring: u64`, `seqno: u32`, `flags: u32` | *(header only)* | v1. Wakes sleeping consumer for `ring` when guest observed `IDLE_BIT`. |
| `191` | `vkWriteRingExtraMESA` | `controlq` | `ring: u64`, `offset: u64` (`size_t`), `value: u32` | *(header only)* | v1. Atomically writes `u32` `value` at `extraOffset + offset` (`Release`) inside ring shmem. |
| `192` | `vkGetMemoryResourcePropertiesMESA` | Ring | `device: u64`, `resourceId: u32`, `pMemoryResourceProperties: ptr(VkMemoryResourcePropertiesMESA_partial)` | `ret: i32`, `pMemoryResourceProperties: ptr(VkMemoryResourcePropertiesMESA)` | v1. Queries `memoryTypeBits` (and optional chained `VkMemoryResourceAllocationSizePropertiesMESA::allocationSize`) for a virtio-gpu DMA-BUF/blob `resourceId`. |
| `244` | `vkResetFenceResourceMESA` | Ring | `device: u64`, `fence: u64` | *(header only)* | v1. Legacy external fence resource reset (unused when `supports_multiple_timelines = 1`). |
| `245` | `vkWaitSemaphoreResourceMESA` | Ring | `device: u64`, `semaphore: u64` | *(header only)* | v1. Legacy external semaphore resource wait (unused when `supports_multiple_timelines = 1`). |
| `246` | `vkImportSemaphoreResourceMESA` | Ring | `device: u64`, `pImportSemaphoreResourceInfo: ptr(VkImportSemaphoreResourceInfoMESA)` | *(header only)* | v1. Legacy external semaphore resource import (unused when `supports_multiple_timelines = 1`). |
| `251` | `vkSubmitVirtqueueSeqnoMESA` | `controlq` | `ring: u64`, `seqno: u64` | *(header only)* | v1. Advances `controlq -> ring` barrier for `ring` to `seqno` (sent on `ring_idx = 0`). |
| `252` | `vkWaitVirtqueueSeqnoMESA` | Ring | `seqno: u64` | *(header only)* | v1. Stalls current ring consumer until `vkSubmitVirtqueueSeqnoMESA(this_ring, >= seqno)` has executed on `controlq`. |
| `253` | `vkWaitRingSeqnoMESA` | `controlq` | `ring: u64`, `seqno: u64` | *(header only)* | v1. Stalls `controlq` submission until `ring` has consumed `>= seqno` (used before `RESOURCE_CREATE_BLOB` export on `ring_idx = 0`, and on `ring_idx = 1..=63` to attach virtio-gpu timeline fence after `vkQueueSubmit`/`2`). |
| `297` | `vkCopyImageToMemoryMESA` | Ring | `device: u64`, `pCopyImageToMemoryInfo: ptr(VkCopyImageToMemoryInfoMESA)`, `dataSize: u64`, `pData: u64(ptr ? dataSize : 0)` | `ret: i32`, `pData: blob[dataSize]` | v3. Optional `VK_EXT_host_image_copy` readback; not emitted if spec version `< 3`. |
| `298` | `vkCopyMemoryToImageMESA` | Ring | `device: u64`, `pCopyMemoryToImageInfo: ptr(VkCopyMemoryToImageInfoMESA)` | `ret: i32` | v3. Optional `VK_EXT_host_image_copy` upload; not emitted if spec version `< 3`. |
| `335` | `vkWriteSamplerDescriptorMESA` | Ring | `device: u64`, `pSampler: ptr(VkSamplerCreateInfo)`, `dataSize: u64`, `pData: u64(ptr ? dataSize : 0)` | `ret: i32`, `pData: blob[dataSize]` | v4. Optional `VK_EXT_descriptor_heap`; not emitted unless ext advertised. |
| `336` | `vkWriteResourceDescriptorMESA` | Ring | `device: u64`, `pResource: ptr(VkResourceDescriptorInfoEXT)`, `dataSize: u64`, `pData: u64(ptr ? dataSize : 0)` | `ret: i32`, `pData: blob[dataSize]` | v4. Optional `VK_EXT_descriptor_heap`; not emitted unless ext advertised. |

**Historical `100000` Suffix Note:** In `venus-protocol v1.x` (`VK_MESA_VENUS_PROTOCOL_SPEC_VERSION >= 1`), the earlier experimental `100000` suffix was removed from commands `244`–`246`, `251`–`253`, and `VkMemoryResourceAllocationSizePropertiesMESA` (preserving the same wire command IDs and structure type offsets), and the experimental `vkGetVenusExperimentalFeatureData100000MESA` command was **removed completely** in favor of finalized capset fields and `vk_mesa_venus_protocol_spec_version`.

---

## 4. Core Vulkan 1.x Command Wire IDs & Field Order (`os/gpu_exec` Bring-Up Subset)

[COMMUNITY-RE] Notation used in the tables below:
- `u64` handles denote `vn_object_id` (`0` = `VK_NULL_HANDLE`).
- `pAlloc` denotes `pAllocator: u64(0)` (always 8 zero bytes on the wire; non-zero is fatal).
- `ptr(T)` denotes `u64(0|1)` followed by `T` if `1`.
- `arr<N>(T)` denotes `u64(0|N)` followed by `N` elements of `T` if non-zero.
- `cstr` denotes `u64(0|len+1)` followed by NUL-terminated bytes padded to 4 bytes.
- `out_ptr_u64` denotes an `INVALID` simple output pointer encoded in the request as `u64(0|1)` only (no value).
- `PARTIAL` denotes `_partial` request encoding per Section 2.5.
- KHR/EXT aliases share identical `VkCommandTypeEXT` values (e.g., `vkGetPhysicalDeviceProperties2KHR == vkGetPhysicalDeviceProperties2 == 148`).

### 4.1 Instance & PhysicalDevice Commands

| ID | Command | Request Wire Parameters (after 8-byte header) | Reply Wire Payload (after 4-byte `cmd_type`) | Mesa Call Pattern |
|---:|---|---|---|---|
| `137` | `vkEnumerateInstanceVersion` | `pApiVersion: out_ptr_u64` | `ret: i32`, `pApiVersion: ptr(u32)` | Sync (mandatory in `vkCreateInstance`; must return `>= 0x0040_1000` = 1.1.0). |
| `0` | `vkCreateInstance` | `pCreateInfo: ptr(VkInstanceCreateInfo)`, `pAlloc`, `pInstance: ptr(u64 PARTIAL)` | `ret: i32`, `pInstance: ptr(u64)` | Sync. Mesa strips extension list to `0`. |
| `1` | `vkDestroyInstance` | `instance: u64`, `pAlloc` | *(header only)* | Async (`flags = 0`), then guest waits for `ring_seqno`. |
| `2` | `vkEnumeratePhysicalDevices` | `instance: u64`, `pPhysicalDeviceCount: ptr(u32)`, `pPhysicalDevices: opt arr<*count>(u64 PARTIAL)` | `ret: i32`, `pPhysicalDeviceCount: ptr(u32)`, `pPhysicalDevices: opt arr<*count>(u64)` | Sync two-call pattern: first with `pPhysicalDevices = 0u64` to get count, second with guest-assigned `vn_object_id` array. |
| `143` | `vkEnumeratePhysicalDeviceGroups` | `instance: u64`, `pPhysicalDeviceGroupCount: ptr(u32)`, `pPhysicalDeviceGroupProperties: opt arr<*count>(VkPhysicalDeviceGroupProperties_partial)` | `ret: i32`, `pPhysicalDeviceGroupCount: ptr(u32)`, `pPhysicalDeviceGroupProperties: opt arr<*count>(VkPhysicalDeviceGroupProperties)` | Sync two-call pattern (mandatory in `vn_EnumeratePhysicalDevices`!). Request sets `physicalDevices[32]` to all `0`; reply fills `physicalDevices[0]` with the physical device's assigned `vn_object_id`. |
| `6` | `vkGetPhysicalDeviceProperties` | `physicalDevice: u64`, `pProperties: ptr(VkPhysicalDeviceProperties_partial [0 B])` | `pProperties: ptr(VkPhysicalDeviceProperties)` | Sync (called first to check `apiVersion >= 1.1`). |
| `148` | `vkGetPhysicalDeviceProperties2` | `physicalDevice: u64`, `pProperties: ptr(VkPhysicalDeviceProperties2_partial)` | `pProperties: ptr(VkPhysicalDeviceProperties2)` | Sync. For `apiVersion == 1.1` + 0 exts, chains the 6 Vulkan 1.1 property structs in Section 4.7. |
| `3` | `vkGetPhysicalDeviceFeatures` | `physicalDevice: u64`, `pFeatures: ptr(VkPhysicalDeviceFeatures_partial [0 B])` | `pFeatures: ptr(VkPhysicalDeviceFeatures)` | Sync (legacy v1; modern Mesa uses `2`). |
| `147` | `vkGetPhysicalDeviceFeatures2` | `physicalDevice: u64`, `pFeatures: ptr(VkPhysicalDeviceFeatures2_partial)` | `pFeatures: ptr(VkPhysicalDeviceFeatures2)` | Sync. For `apiVersion == 1.1` + 0 exts, chains the 6 Vulkan 1.1 feature structs in Section 4.7. |
| `7` | `vkGetPhysicalDeviceQueueFamilyProperties` | `physicalDevice: u64`, `pQueueFamilyPropertyCount: ptr(u32)`, `pQueueFamilyProperties: opt arr<*count>(VkQueueFamilyProperties_partial [0 B])` | `pQueueFamilyPropertyCount: ptr(u32)`, `pQueueFamilyProperties: opt arr<*count>(VkQueueFamilyProperties)` | Sync two-call (legacy v1; modern Mesa uses `2`). |
| `151` | `vkGetPhysicalDeviceQueueFamilyProperties2` | `physicalDevice: u64`, `pQueueFamilyPropertyCount: ptr(u32)`, `pQueueFamilyProperties: opt arr<*count>(VkQueueFamilyProperties2_partial)` | `pQueueFamilyPropertyCount: ptr(u32)`, `pQueueFamilyProperties: opt arr<*count>(VkQueueFamilyProperties2)` | Sync two-call pattern during physical device init. |
| `8` | `vkGetPhysicalDeviceMemoryProperties` | `physicalDevice: u64`, `pMemoryProperties: ptr(VkPhysicalDeviceMemoryProperties_partial [16 B: u64(32), u64(16)])` | `pMemoryProperties: ptr(VkPhysicalDeviceMemoryProperties)` | Sync (legacy v1; modern Mesa uses `2`). |
| `152` | `vkGetPhysicalDeviceMemoryProperties2` | `physicalDevice: u64`, `pMemoryProperties: ptr(VkPhysicalDeviceMemoryProperties2_partial)` | `pMemoryProperties: ptr(VkPhysicalDeviceMemoryProperties2)` | Sync. **Must expose at least one `HOST_VISIBLE \| HOST_COHERENT` memory type.** |
| `14` | `vkEnumerateDeviceExtensionProperties` | `physicalDevice: u64`, `pLayerName: opt cstr`, `pPropertyCount: ptr(u32)`, `pProperties: opt arr<*count>(VkExtensionProperties_partial [0 B])` | `ret: i32`, `pPropertyCount: ptr(u32)`, `pProperties: opt arr<*count>(VkExtensionProperties)` | Sync two-call pattern (`pLayerName = 0u64`). |
| `4` | `vkGetPhysicalDeviceFormatProperties` | `physicalDevice: u64`, `format: i32`, `pFormatProperties: ptr(VkFormatProperties_partial [0 B])` | `pFormatProperties: ptr(VkFormatProperties)` | Sync (legacy v1; modern Mesa uses `2`). |
| `149` | `vkGetPhysicalDeviceFormatProperties2` | `physicalDevice: u64`, `format: i32`, `pFormatProperties: ptr(VkFormatProperties2_partial)` | `pFormatProperties: ptr(VkFormatProperties2)` | Sync (cached per format by Mesa). |
| `5` | `vkGetPhysicalDeviceImageFormatProperties` | `physicalDevice: u64`, `format: i32`, `type: i32`, `tiling: i32`, `usage: u32`, `flags: u32`, `pImageFormatProperties: ptr(VkImageFormatProperties_partial [0 B])` | `ret: i32`, `pImageFormatProperties: ptr(VkImageFormatProperties)` | Sync (legacy v1; modern Mesa uses `2`). |
| `150` | `vkGetPhysicalDeviceImageFormatProperties2` | `physicalDevice: u64`, `pImageFormatInfo: ptr(VkPhysicalDeviceImageFormatInfo2)`, `pImageFormatProperties: ptr(VkImageFormatProperties2_partial)` | `ret: i32`, `pImageFormatProperties: ptr(VkImageFormatProperties2)` | Sync (cached by Mesa). |

### 4.2 Device & Queue Commands

| ID | Command | Request Wire Parameters (after 8-byte header) | Reply Wire Payload (after 4-byte `cmd_type`) | Mesa Call Pattern |
|---:|---|---|---|---|
| `11` | `vkCreateDevice` | `physicalDevice: u64`, `pCreateInfo: ptr(VkDeviceCreateInfo)`, `pAlloc`, `pDevice: ptr(u64 PARTIAL)` | `ret: i32`, `pDevice: ptr(u64)` | Sync. |
| `12` | `vkDestroyDevice` | `device: u64`, `pAlloc` | *(header only)* | Async (or wait-seqno on init error). |
| `17` | `vkGetDeviceQueue` | `device: u64`, `queueFamilyIndex: u32`, `queueIndex: u32`, `pQueue: ptr(u64 PARTIAL)` | `pQueue: ptr(u64)` | Legacy v1; modern Mesa calls `vkGetDeviceQueue2`. |
| `155` | `vkGetDeviceQueue2` | `device: u64`, `pQueueInfo: ptr(VkDeviceQueueInfo2)` (chains `VkDeviceQueueTimelineInfoMESA { ringIdx }`), `pQueue: ptr(u64 PARTIAL)` | `pQueue: ptr(u64)` | Sync inside `vkCreateDevice`. Binds `pQueue` to `ringIdx` (`1..=63`). |
| `18` | `vkQueueSubmit` | `queue: u64`, `submitCount: u32`, `pSubmits: arr<submitCount>(VkSubmitInfo)`, `fence: u64` | `ret: i32` | Async (`flags = 0`) by default (`fence = 0`), followed by `controlq` `SUBMIT_3D(ring_idx = queue.ring_idx)` with `vkWaitRingSeqnoMESA` + out-syncobj; sync if `VN_PERF=no_async_queue_submit`. |
| `206` | `vkQueueSubmit2` | `queue: u64`, `submitCount: u32`, `pSubmits: arr<submitCount>(VkSubmitInfo2)`, `fence: u64` | `ret: i32` | Same as `vkQueueSubmit`; only sent when `synchronization2` feature is enabled (else Mesa lowers 2->1). |
| `19` | `vkQueueWaitIdle` | `queue: u64` | `ret: i32` | Supported on wire; modern Mesa implements via empty submission + internal `ring_idx` syncobj wait. |
| `20` | `vkDeviceWaitIdle` | `device: u64` | `ret: i32` | Supported on wire; modern Mesa lowers to `vkQueueWaitIdle` per queue. |

### 4.3 Memory & Synchronization Commands

| ID | Command | Request Wire Parameters (after 8-byte header) | Reply Wire Payload (after 4-byte `cmd_type`) | Mesa Call Pattern |
|---:|---|---|---|---|
| `21` | `vkAllocateMemory` | `device: u64`, `pAllocateInfo: ptr(VkMemoryAllocateInfo)` (may chain `VkImportMemoryResourceInfoMESA`, `VkMemoryDedicatedAllocateInfo`, `VkExportMemoryAllocateInfo`, `VkMemoryAllocateFlagsInfo`), `pAlloc`, `pMemory: ptr(u64 PARTIAL)` | `ret: i32`, `pMemory: ptr(u64)` | Async by default (`flags = 0`, sync with `VN_PERF=no_async_mem_alloc`). See blob binding note below. |
| `22` | `vkFreeMemory` | `device: u64`, `memory: u64`, `pAlloc` | *(header only)* | Async (after unreffing/closing any attached blob BO). |
| `35` | `vkCreateFence` | `device: u64`, `pCreateInfo: ptr(VkFenceCreateInfo)`, `pAlloc`, `pFence: ptr(u64 PARTIAL)` | `ret: i32`, `pFence: ptr(u64)` | Legacy/vtest; with `supports_multiple_timelines = 1`, Mesa implements fences via guest `drm_syncobj` and `ring_idx` without wire fence objects. |
| `36` | `vkDestroyFence` | `device: u64`, `fence: u64`, `pAlloc` | *(header only)* | Same as `vkCreateFence`. |
| `37` | `vkResetFences` | `device: u64`, `fenceCount: u32`, `pFences: arr<fenceCount>(u64)` | `ret: i32` | Same as `vkCreateFence`. |
| `38` | `vkGetFenceStatus` | `device: u64`, `fence: u64` | `ret: i32` | Same as `vkCreateFence` (`VK_SUCCESS` = `0`, `VK_NOT_READY` = `1`). |
| `39` | `vkWaitForFences` | `device: u64`, `fenceCount: u32`, `pFences: arr<fenceCount>(u64)`, `waitAll: u32`, `timeout: u64` | `ret: i32` | Same as `vkCreateFence` (`VK_SUCCESS` = `0`, `VK_TIMEOUT` = `2`). |
| `40` | `vkCreateSemaphore` | `device: u64`, `pCreateInfo: ptr(VkSemaphoreCreateInfo)` (optional `VkSemaphoreTypeCreateInfo`), `pAlloc`, `pSemaphore: ptr(u64 PARTIAL)` | `ret: i32`, `pSemaphore: ptr(u64)` | Async (`flags = 0`) for device-only and timeline semaphores. |
| `41` | `vkDestroySemaphore` | `device: u64`, `semaphore: u64`, `pAlloc` | *(header only)* | Async (`flags = 0`). |
| `172` | `vkGetSemaphoreCounterValue` | `device: u64`, `semaphore: u64`, `pValue: out_ptr_u64` | `ret: i32`, `pValue: ptr(u64)` | Sync (only if timeline semaphore enabled without drm_syncobj timeline or fallback). |
| `173` | `vkWaitSemaphores` | `device: u64`, `pWaitInfo: ptr(VkSemaphoreWaitInfo)`, `timeout: u64` | `ret: i32` | Async/sync (timeline semaphore host wait). |
| `174` | `vkSignalSemaphore` | `device: u64`, `pSignalInfo: ptr(VkSemaphoreSignalInfo)` | `ret: i32` | Async (`flags = 0`, timeline semaphore host signal). |

**Host-Visible Memory & `blob_id` Binding Protocol (`vkAllocateMemory` <-> `virtio-gpu` Blobs):**
- **Mode A (`capset.use_guest_vram == 0`, standard `HOST3D`):**
  1. Guest sends `vkAllocateMemory(device, info, NULL, &mem_id)` on the Venus ring (async, producing `alloc_seqno`). Host allocates `Placement::HostVisible` (or `Placement::Device`) memory and associates it with guest key `mem_id`.
  2. When the guest application first calls `vkMapMemory`/`vkMapMemory2` (or exports a DMA-BUF), Mesa issues `DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB` with `blob_mem = VIRTGPU_BLOB_MEM_HOST3D`, `blob_flags = VIRTGPU_BLOB_FLAG_USE_MAPPABLE`, **`blob_id = mem_id`**, and (if `head < alloc_seqno`) an embedded command buffer containing `vkWaitRingSeqnoMESA(ring_id, alloc_seqno)`.
  3. Host waits for `alloc_seqno`, looks up the `VkDeviceMemory` keyed by `blob_id == mem_id`, and maps its backing `HostPages` into the guest's `virtio-gpu` PCI SHM aperture. `vkMapMemory`/`vkUnmapMemory`/`vkFlushMappedMemoryRanges`/`vkInvalidateMappedMemoryRanges` never travel over the Venus ring because Linux `virtio-gpu` maps the blob coherently.
- **Mode B (`capset.use_guest_vram == 1`, guest-allocated SHM heap):**
  1. For `HOST_VISIBLE` or exportable allocations, guest first issues `RESOURCE_CREATE_BLOB` (`blob_id = mem_id`, obtaining `res_id`), then performs a `vkSubmitVirtqueueSeqnoMESA`/`vkWaitVirtqueueSeqnoMESA` roundtrip, and finally sends `vkAllocateMemory` with `VkImportMemoryResourceInfoMESA { sType = 1000384002, resourceId = res_id }` chained in `pAllocateInfo->pNext`.
  2. Host binds `mem_id` to the existing `res_id` allocation.

### 4.4 Resources & Descriptors Commands

| ID | Command | Request Wire Parameters (after 8-byte header) | Reply Wire Payload (after 4-byte `cmd_type`) | Mesa Call Pattern |
|---:|---|---|---|---|
| `50` | `vkCreateBuffer` | `device: u64`, `pCreateInfo: ptr(VkBufferCreateInfo)`, `pAlloc`, `pBuffer: ptr(u64 PARTIAL)` | `ret: i32`, `pBuffer: ptr(u64)` | Sync on buffer-reqs cache miss (followed immediately by `vkGetBufferMemoryRequirements2`); async on cache hit. |
| `51` | `vkDestroyBuffer` | `device: u64`, `buffer: u64`, `pAlloc` | *(header only)* | Async. |
| `30` | `vkGetBufferMemoryRequirements` | `device: u64`, `buffer: u64`, `pMemoryRequirements: ptr(VkMemoryRequirements_partial [0 B])` | `pMemoryRequirements: ptr(VkMemoryRequirements)` | Legacy v1; modern Mesa uses `2`. |
| `145` | `vkGetBufferMemoryRequirements2` | `device: u64`, `pInfo: ptr(VkBufferMemoryRequirementsInfo2)`, `pMemoryRequirements: ptr(VkMemoryRequirements2_partial)` | `pMemoryRequirements: ptr(VkMemoryRequirements2)` | Sync. Mesa chains `VkMemoryDedicatedRequirements` (`1000127000`) in `pMemoryRequirements->pNext`. |
| `28` | `vkBindBufferMemory` | `device: u64`, `buffer: u64`, `memory: u64`, `memoryOffset: u64` | `ret: i32` | Legacy v1; modern Mesa uses `2`. |
| `138` | `vkBindBufferMemory2` | `device: u64`, `bindInfoCount: u32`, `pBindInfos: arr<bindInfoCount>(VkBindBufferMemoryInfo)` | `ret: i32` | Async (`flags = 0`). |
| `54` | `vkCreateImage` | `device: u64`, `pCreateInfo: ptr(VkImageCreateInfo)`, `pAlloc`, `pImage: ptr(u64 PARTIAL)` | `ret: i32`, `pImage: ptr(u64)` | Sync on image-reqs cache miss; async on cache hit. |
| `55` | `vkDestroyImage` | `device: u64`, `image: u64`, `pAlloc` | *(header only)* | Async. |
| `31` | `vkGetImageMemoryRequirements` | `device: u64`, `image: u64`, `pMemoryRequirements: ptr(VkMemoryRequirements_partial [0 B])` | `pMemoryRequirements: ptr(VkMemoryRequirements)` | Legacy v1; modern Mesa uses `2`. |
| `144` | `vkGetImageMemoryRequirements2` | `device: u64`, `pInfo: ptr(VkImageMemoryRequirementsInfo2)`, `pMemoryRequirements: ptr(VkMemoryRequirements2_partial)` | `pMemoryRequirements: ptr(VkMemoryRequirements2)` | Sync. Mesa chains `VkMemoryDedicatedRequirements` (`1000127000`). |
| `29` | `vkBindImageMemory` | `device: u64`, `image: u64`, `memory: u64`, `memoryOffset: u64` | `ret: i32` | Legacy v1; modern Mesa uses `2`. |
| `139` | `vkBindImageMemory2` | `device: u64`, `bindInfoCount: u32`, `pBindInfos: arr<bindInfoCount>(VkBindImageMemoryInfo)` | `ret: i32` | Async (`flags = 0`). |
| `57` | `vkCreateImageView` | `device: u64`, `pCreateInfo: ptr(VkImageViewCreateInfo)`, `pAlloc`, `pView: ptr(u64 PARTIAL)` | `ret: i32`, `pView: ptr(u64)` | Async (`flags = 0`). |
| `58` | `vkDestroyImageView` | `device: u64`, `imageView: u64`, `pAlloc` | *(header only)* | Async. |
| `70` | `vkCreateSampler` | `device: u64`, `pCreateInfo: ptr(VkSamplerCreateInfo)`, `pAlloc`, `pSampler: ptr(u64 PARTIAL)` | `ret: i32`, `pSampler: ptr(u64)` | Async (`flags = 0`). |
| `71` | `vkDestroySampler` | `device: u64`, `sampler: u64`, `pAlloc` | *(header only)* | Async. |
| `72` | `vkCreateDescriptorSetLayout` | `device: u64`, `pCreateInfo: ptr(VkDescriptorSetLayoutCreateInfo)`, `pAlloc`, `pSetLayout: ptr(u64 PARTIAL)` | `ret: i32`, `pSetLayout: ptr(u64)` | Async (`flags = 0`). |
| `73` | `vkDestroyDescriptorSetLayout` | `device: u64`, `descriptorSetLayout: u64`, `pAlloc` | *(header only)* | Async. |
| `74` | `vkCreateDescriptorPool` | `device: u64`, `pCreateInfo: ptr(VkDescriptorPoolCreateInfo)`, `pAlloc`, `pDescriptorPool: ptr(u64 PARTIAL)` | `ret: i32`, `pDescriptorPool: ptr(u64)` | Async (`flags = 0`). |
| `75` | `vkDestroyDescriptorPool` | `device: u64`, `descriptorPool: u64`, `pAlloc` | *(header only)* | Async. |
| `76` | `vkResetDescriptorPool` | `device: u64`, `descriptorPool: u64`, `flags: u32` | `ret: i32` | Async (`flags = 0`). |
| `77` | `vkAllocateDescriptorSets` | `device: u64`, `pAllocateInfo: ptr(VkDescriptorSetAllocateInfo)`, `pDescriptorSets: arr<pAllocateInfo->descriptorSetCount>(u64 PARTIAL)` | `ret: i32`, `pDescriptorSets: arr<pAllocateInfo->descriptorSetCount>(u64)` | Async when pool tracking guarantees space; sync otherwise. |
| `78` | `vkFreeDescriptorSets` | `device: u64`, `descriptorPool: u64`, `descriptorSetCount: u32`, `pDescriptorSets: arr<descriptorSetCount>(u64)` | `ret: i32` | Async (`flags = 0`). |
| `79` | `vkUpdateDescriptorSets` | `device: u64`, `descriptorWriteCount: u32`, `pDescriptorWrites: arr<descriptorWriteCount>(VkWriteDescriptorSet)`, `descriptorCopyCount: u32`, `pDescriptorCopies: arr<descriptorCopyCount>(VkCopyDescriptorSet)` | *(header only)* | Async (`flags = 0`). |

### 4.5 Shaders, Pipelines & RenderPass Commands

| ID | Command | Request Wire Parameters (after 8-byte header) | Reply Wire Payload (after 4-byte `cmd_type`) | Mesa Call Pattern |
|---:|---|---|---|---|
| `59` | `vkCreateShaderModule` | `device: u64`, `pCreateInfo: ptr(VkShaderModuleCreateInfo)`, `pAlloc`, `pShaderModule: ptr(u64 PARTIAL)` | `ret: i32`, `pShaderModule: ptr(u64)` | Async (`flags = 0`). `pCode` is `arr<codeSize / 4>(u32)`. |
| `60` | `vkDestroyShaderModule` | `device: u64`, `shaderModule: u64`, `pAlloc` | *(header only)* | Async. |
| `68` | `vkCreatePipelineLayout` | `device: u64`, `pCreateInfo: ptr(VkPipelineLayoutCreateInfo)`, `pAlloc`, `pPipelineLayout: ptr(u64 PARTIAL)` | `ret: i32`, `pPipelineLayout: ptr(u64)` | Async (`flags = 0`). |
| `69` | `vkDestroyPipelineLayout` | `device: u64`, `pipelineLayout: u64`, `pAlloc` | *(header only)* | Async. |
| `66` | `vkCreateComputePipelines` | `device: u64`, `pipelineCache: u64`, `createInfoCount: u32`, `pCreateInfos: arr<createInfoCount>(VkComputePipelineCreateInfo)`, `pAlloc`, `pPipelines: arr<createInfoCount>(u64 PARTIAL)` | `ret: i32`, `pPipelines: arr<createInfoCount>(u64)` | Async on main thread (may use TLS ring when sync). |
| `65` | `vkCreateGraphicsPipelines` | `device: u64`, `pipelineCache: u64`, `createInfoCount: u32`, `pCreateInfos: arr<createInfoCount>(VkGraphicsPipelineCreateInfo)`, `pAlloc`, `pPipelines: arr<createInfoCount>(u64 PARTIAL)` | `ret: i32`, `pPipelines: arr<createInfoCount>(u64)` | Async on main thread (may use TLS ring when sync). |
| `67` | `vkDestroyPipeline` | `device: u64`, `pipeline: u64`, `pAlloc` | *(header only)* | Async. |
| `82` | `vkCreateRenderPass` | `device: u64`, `pCreateInfo: ptr(VkRenderPassCreateInfo)`, `pAlloc`, `pRenderPass: ptr(u64 PARTIAL)` | `ret: i32`, `pRenderPass: ptr(u64)` | Async (`flags = 0`). |
| `167` | `vkCreateRenderPass2` | `device: u64`, `pCreateInfo: ptr(VkRenderPassCreateInfo2)`, `pAlloc`, `pRenderPass: ptr(u64 PARTIAL)` | `ret: i32`, `pRenderPass: ptr(u64)` | Async (`flags = 0`). |
| `83` | `vkDestroyRenderPass` | `device: u64`, `renderPass: u64`, `pAlloc` | *(header only)* | Async. |
| `80` | `vkCreateFramebuffer` | `device: u64`, `pCreateInfo: ptr(VkFramebufferCreateInfo)`, `pAlloc`, `pFramebuffer: ptr(u64 PARTIAL)` | `ret: i32`, `pFramebuffer: ptr(u64)` | Async (`flags = 0`). |
| `81` | `vkDestroyFramebuffer` | `device: u64`, `framebuffer: u64`, `pAlloc` | *(header only)* | Async. |

### 4.6 Command Pool & Command Buffer Commands

[COMMUNITY-RE] Mesa batches `vkBeginCommandBuffer`, all `vkCmd*`, and `vkEndCommandBuffer` into a per-command-buffer CS shmem (`cmd_flags = 0`), then flushes the whole sequence on `vkEndCommandBuffer` (inline in the ring if `<= direct_size`, or via `vkExecuteCommandStreamsMESA`).

| ID | Command | Request Wire Parameters (after 8-byte header) | Reply Wire Payload (after 4-byte `cmd_type`) |
|---:|---|---|---|
| `85` | `vkCreateCommandPool` | `device: u64`, `pCreateInfo: ptr(VkCommandPoolCreateInfo)`, `pAlloc`, `pCommandPool: ptr(u64 PARTIAL)` | `ret: i32`, `pCommandPool: ptr(u64)` |
| `86` | `vkDestroyCommandPool` | `device: u64`, `commandPool: u64`, `pAlloc` | *(header only)* |
| `87` | `vkResetCommandPool` | `device: u64`, `commandPool: u64`, `flags: u32` | `ret: i32` |
| `88` | `vkAllocateCommandBuffers` | `device: u64`, `pAllocateInfo: ptr(VkCommandBufferAllocateInfo)`, `pCommandBuffers: arr<pAllocateInfo->commandBufferCount>(u64 PARTIAL)` | `ret: i32`, `pCommandBuffers: arr<pAllocateInfo->commandBufferCount>(u64)` |
| `89` | `vkFreeCommandBuffers` | `device: u64`, `commandPool: u64`, `commandBufferCount: u32`, `pCommandBuffers: arr<commandBufferCount>(u64)` | *(header only)* |
| `90` | `vkBeginCommandBuffer` | `commandBuffer: u64`, `pBeginInfo: ptr(VkCommandBufferBeginInfo)` | `ret: i32` |
| `91` | `vkEndCommandBuffer` | `commandBuffer: u64` | `ret: i32` |
| `92` | `vkResetCommandBuffer` | `commandBuffer: u64`, `flags: u32` | `ret: i32` |
| `93` | `vkCmdBindPipeline` | `commandBuffer: u64`, `pipelineBindPoint: i32`, `pipeline: u64` | *(header only)* |
| `103` | `vkCmdBindDescriptorSets` | `commandBuffer: u64`, `pipelineBindPoint: i32`, `layout: u64`, `firstSet: u32`, `descriptorSetCount: u32`, `pDescriptorSets: arr<descriptorSetCount>(u64)`, `dynamicOffsetCount: u32`, `pDynamicOffsets: arr<dynamicOffsetCount>(u32)` | *(header only)* |
| `132` | `vkCmdPushConstants` | `commandBuffer: u64`, `layout: u64`, `stageFlags: u32`, `offset: u32`, `size: u32`, `pValues: blob[size]` (`u64(size)` + padded bytes) | *(header only)* |
| `110` | `vkCmdDispatch` | `commandBuffer: u64`, `groupCountX: u32`, `groupCountY: u32`, `groupCountZ: u32` | *(header only)* |
| `126` | `vkCmdPipelineBarrier` | `commandBuffer: u64`, `srcStageMask: u32`, `dstStageMask: u32`, `dependencyFlags: u32`, `memoryBarrierCount: u32`, `pMemoryBarriers: arr<memoryBarrierCount>(VkMemoryBarrier)`, `bufferMemoryBarrierCount: u32`, `pBufferMemoryBarriers: arr<bufferMemoryBarrierCount>(VkBufferMemoryBarrier)`, `imageMemoryBarrierCount: u32`, `pImageMemoryBarriers: arr<imageMemoryBarrierCount>(VkImageMemoryBarrier)` | *(header only)* |
| `204` | `vkCmdPipelineBarrier2` | `commandBuffer: u64`, `pDependencyInfo: ptr(VkDependencyInfo)` | *(header only)* |
| `112` | `vkCmdCopyBuffer` | `commandBuffer: u64`, `srcBuffer: u64`, `dstBuffer: u64`, `regionCount: u32`, `pRegions: arr<regionCount>(VkBufferCopy)` | *(header only)* |
| `118` | `vkCmdFillBuffer` | `commandBuffer: u64`, `dstBuffer: u64`, `dstOffset: u64`, `size: u64`, `data: u32` | *(header only)* |
| `117` | `vkCmdUpdateBuffer` | `commandBuffer: u64`, `dstBuffer: u64`, `dstOffset: u64`, `dataSize: u64`, `pData: blob[dataSize]` | *(header only)* |
| `115` | `vkCmdCopyBufferToImage` | `commandBuffer: u64`, `srcBuffer: u64`, `dstImage: u64`, `dstImageLayout: i32`, `regionCount: u32`, `pRegions: arr<regionCount>(VkBufferImageCopy)` | *(header only)* |
| `116` | `vkCmdCopyImageToBuffer` | `commandBuffer: u64`, `srcImage: u64`, `srcImageLayout: i32`, `dstBuffer: u64`, `regionCount: u32`, `pRegions: arr<regionCount>(VkBufferImageCopy)` | *(header only)* |
| `133` | `vkCmdBeginRenderPass` | `commandBuffer: u64`, `pRenderPassBegin: ptr(VkRenderPassBeginInfo)`, `contents: i32` | *(header only)* |
| `168` | `vkCmdBeginRenderPass2` | `commandBuffer: u64`, `pRenderPassBegin: ptr(VkRenderPassBeginInfo)`, `pSubpassBeginInfo: ptr(VkSubpassBeginInfo)` | *(header only)* |
| `135` | `vkCmdEndRenderPass` | `commandBuffer: u64` | *(header only)* |
| `170` | `vkCmdEndRenderPass2` | `commandBuffer: u64`, `pSubpassEndInfo: ptr(VkSubpassEndInfo)` | *(header only)* |
| `94` | `vkCmdSetViewport` | `commandBuffer: u64`, `firstViewport: u32`, `viewportCount: u32`, `pViewports: arr<viewportCount>(VkViewport)` | *(header only)* |
| `95` | `vkCmdSetScissor` | `commandBuffer: u64`, `firstScissor: u32`, `scissorCount: u32`, `pScissors: arr<scissorCount>(VkRect2D)` | *(header only)* |
| `105` | `vkCmdBindVertexBuffers` | `commandBuffer: u64`, `firstBinding: u32`, `bindingCount: u32`, `pBuffers: arr<bindingCount>(u64)`, `pOffsets: arr<bindingCount>(u64)` | *(header only)* |
| `104` | `vkCmdBindIndexBuffer` | `commandBuffer: u64`, `buffer: u64`, `offset: u64`, `indexType: i32` | *(header only)* |
| `106` | `vkCmdDraw` | `commandBuffer: u64`, `vertexCount: u32`, `instanceCount: u32`, `firstVertex: u32`, `firstInstance: u32` | *(header only)* |
| `107` | `vkCmdDrawIndexed` | `commandBuffer: u64`, `indexCount: u32`, `instanceCount: u32`, `firstIndex: u32`, `vertexOffset: i32`, `firstInstance: u32` | *(header only)* |

*(Note: `vkCmdFillBuffer` and `vkCmdUpdateBuffer` are included because Mesa emits `vkCmdFillBuffer` for event/semaphore feedback slots and `os/gpu_exec` already supports both natively via `RecordCmd::FillBuffer` and `RecordCmd::UpdateBuffer`.)*

### 4.7 Core Vulkan Struct Wire Layouts & Golden Byte Counts

[COMMUNITY-RE] All chained structs begin with `sType: i32` followed by recursive `pNext` (Section 2.4), then `_self` fields listed below in exact declaration order.

#### Instance, Device & Discovery Structs

| Struct | `sType` | `_self` Wire Fields (after `sType`, `pNext`, if any) | Fixed Size (`pNext = NULL`) |
|---|---:|---|---:|
| `VkApplicationInfo` | `0` | `pApplicationName: opt cstr`, `applicationVersion: u32`, `pEngineName: opt cstr`, `engineVersion: u32`, `apiVersion: u32` | var |
| `VkInstanceCreateInfo` | `1` | `flags: u32`, `pApplicationInfo: opt ptr(VkApplicationInfo)`, `enabledLayerCount: u32`, `ppEnabledLayerNames: arr<enabledLayerCount>(cstr)`, `enabledExtensionCount: u32`, `ppEnabledExtensionNames: arr<enabledExtensionCount>(cstr)` | var |
| `VkDeviceQueueCreateInfo` | `2` | `flags: u32`, `queueFamilyIndex: u32`, `queueCount: u32`, `pQueuePriorities: arr<queueCount>(f32)` | var |
| `VkDeviceCreateInfo` | `3` | `flags: u32`, `queueCreateInfoCount: u32`, `pQueueCreateInfos: arr<queueCreateInfoCount>(VkDeviceQueueCreateInfo)`, `enabledLayerCount: u32`, `ppEnabledLayerNames: arr<enabledLayerCount>(cstr)`, `enabledExtensionCount: u32`, `ppEnabledExtensionNames: arr<enabledExtensionCount>(cstr)`, `pEnabledFeatures: opt ptr(VkPhysicalDeviceFeatures)` | var |
| `VkDeviceQueueInfo2` | `1000145003` | `flags: u32`, `queueFamilyIndex: u32`, `queueIndex: u32` | `24 B` |
| `VkPhysicalDeviceProperties` | — | `apiVersion: u32`, `driverVersion: u32`, `vendorID: u32`, `deviceID: u32`, `deviceType: i32`, `deviceName: static_arr<256>(char)` (`u64(256)` + 256 B), `pipelineCacheUUID: static_arr<16>(u8)` (`u64(16)` + 16 B), `limits: VkPhysicalDeviceLimits` (`540 B`), `sparseProperties: VkPhysicalDeviceSparseProperties` (`20 B`) | **868 B** |
| `VkPhysicalDeviceProperties2` | `1000059001` | `properties: VkPhysicalDeviceProperties` | **880 B** |
| `VkPhysicalDeviceFeatures` | — | 55 consecutive `VkBool32` (`u32`) fields in Vulkan 1.0 order (`robustBufferAccess` .. `inheritedQueries`) | **220 B** |
| `VkPhysicalDeviceFeatures2` | `1000059000` | `features: VkPhysicalDeviceFeatures` | **232 B** |
| `VkQueueFamilyProperties` | — | `queueFlags: u32`, `queueCount: u32`, `timestampValidBits: u32`, `minImageTransferGranularity: VkExtent3D` (`3 × u32`) | **24 B** |
| `VkQueueFamilyProperties2` | `1000059005` | `queueFamilyProperties: VkQueueFamilyProperties` | **36 B** |
| `VkMemoryType` | — | `propertyFlags: u32`, `heapIndex: u32` | **8 B** |
| `VkMemoryHeap` | — | `size: u64`, `flags: u32` | **12 B** |
| `VkPhysicalDeviceMemoryProperties` | — | `memoryTypeCount: u32`, `memoryTypes: static_arr<32>(VkMemoryType)` (`u64(32)` + 256 B), `memoryHeapCount: u32`, `memoryHeaps: static_arr<16>(VkMemoryHeap)` (`u64(16)` + 192 B) | **472 B** |
| `VkPhysicalDeviceMemoryProperties2` | `1000059006` | `memoryProperties: VkPhysicalDeviceMemoryProperties` | **484 B** |
| `VkExtensionProperties` | — | `extensionName: static_arr<256>(char)` (`u64(256)` + 256 B), `specVersion: u32` | **268 B** |
| `VkFormatProperties` | — | `linearTilingFeatures: u32`, `optimalTilingFeatures: u32`, `bufferFeatures: u32` | **12 B** |
| `VkFormatProperties2` | `1000059002` | `formatProperties: VkFormatProperties` | **24 B** |
| `VkPhysicalDeviceImageFormatInfo2` | `1000059004` | `format: i32`, `type: i32`, `tiling: i32`, `usage: u32`, `flags: u32` | **32 B** |
| `VkImageFormatProperties` | — | `maxExtent: VkExtent3D` (`12 B`), `maxMipLevels: u32`, `maxArrayLayers: u32`, `sampleCounts: u32`, `maxResourceSize: u64` | **32 B** |
| `VkImageFormatProperties2` | `1000059003` | `imageFormatProperties: VkImageFormatProperties` | **44 B** |
| `VkPhysicalDeviceGroupProperties` | `1000070000` | `physicalDeviceCount: u32`, `physicalDevices: static_arr<32>(u64)` (`u64(32)` + 256 B), `subsetAllocation: u32` | **284 B** |

**`VkPhysicalDeviceLimits` (`540 B` total, 106 fields in Vulkan 1.0 order):**
- Contains 91 4-byte scalars (`u32`/`i32`/`f32`/`VkBool32`), 9 8-byte scalars (`bufferImageGranularity`, `sparseAddressSpaceSize`, `minMemoryMapAlignment` (`size_t` -> `u64`), `minTexelBufferOffsetAlignment`, `minUniformBufferOffsetAlignment`, `minStorageBufferOffsetAlignment`, `optimalBufferCopyOffsetAlignment`, `optimalBufferCopyRowPitchAlignment`, `nonCoherentAtomSize`), and **6 fixed-size arrays each preceded by a `u64` count**:
  - field 52: `maxComputeWorkGroupCount` -> `u64(3)` + `[u32; 3]` (20 B)
  - field 54: `maxComputeWorkGroupSize` -> `u64(3)` + `[u32; 3]` (20 B)
  - field 63: `maxViewportDimensions` -> `u64(2)` + `[u32; 2]` (16 B)
  - field 64: `viewportBoundsRange` -> `u64(2)` + `[f32; 2]` (16 B)
  - field 97: `pointSizeRange` -> `u64(2)` + `[f32; 2]` (16 B)
  - field 98: `lineWidthRange` -> `u64(2)` + `[f32; 2]` (16 B)
- `VkPhysicalDeviceSparseProperties` (`20 B`): 5 consecutive `VkBool32` (`u32`) fields.

#### Mandatory Vulkan 1.1 `pNext` Structs Chained by Mesa on `apiVersion == 1.1`

[COMMUNITY-RE] When the host reports `apiVersion = VK_API_VERSION_1_1` (`0x0040_1000`) and zero optional device extensions, Mesa chains exactly these 12 core Vulkan 1.1 structs in `vkGetPhysicalDeviceFeatures2` and `vkGetPhysicalDeviceProperties2` (plus `VkMemoryDedicatedRequirements` on memory-requirement queries). All 12 have **0-byte `_self_partial`** in the request.

| Struct | `sType` | `_self` Wire Fields (reply) | Full Size (`pNext = NULL`) |
|---|---:|---|---:|
| `VkPhysicalDevice16BitStorageFeatures` | `1000083000` | `storageBuffer16BitAccess`, `uniformAndStorageBuffer16BitAccess`, `storagePushConstant16`, `storageInputOutput16` (`4 × u32`) | **28 B** |
| `VkPhysicalDeviceMultiviewFeatures` | `1000053001` | `multiview`, `multiviewGeometryShader`, `multiviewTessellationShader` (`3 × u32`) | **24 B** |
| `VkPhysicalDeviceProtectedMemoryFeatures` | `1000145001` | `protectedMemory: u32` | **16 B** |
| `VkPhysicalDeviceSamplerYcbcrConversionFeatures` | `1000156004` | `samplerYcbcrConversion: u32` | **16 B** |
| `VkPhysicalDeviceShaderDrawParametersFeatures` | `1000063000` | `shaderDrawParameters: u32` | **16 B** |
| `VkPhysicalDeviceVariablePointersFeatures` | `1000120000` | `variablePointersStorageBuffer: u32`, `variablePointers: u32` | **20 B** |
| `VkPhysicalDeviceIDProperties` | `1000071004` | `deviceUUID: static_arr<16>(u8)` (24 B), `driverUUID: static_arr<16>(u8)` (24 B), `deviceLUID: static_arr<8>(u8)` (16 B), `deviceNodeMask: u32`, `deviceLUIDValid: u32` | **84 B** |
| `VkPhysicalDeviceSubgroupProperties` | `1000094000` | `subgroupSize: u32`, `supportedStages: u32`, `supportedOperations: u32`, `quadOperationsInAllStages: u32` | **28 B** |
| `VkPhysicalDevicePointClippingProperties` | `1000117000` | `pointClippingBehavior: i32` | **16 B** |
| `VkPhysicalDeviceMultiviewProperties` | `1000053002` | `maxMultiviewViewCount: u32`, `maxMultiviewInstanceIndex: u32` | **20 B** |
| `VkPhysicalDeviceProtectedMemoryProperties` | `1000145002` | `protectedNoFault: u32` | **16 B** |
| `VkPhysicalDeviceMaintenance3Properties` | `1000168000` | `maxPerSetDescriptors: u32`, `maxMemoryAllocationSize: u64` | **24 B** |
| `VkMemoryDedicatedRequirements` | `1000127000` | `prefersDedicatedAllocation: u32`, `requiresDedicatedAllocation: u32` | **20 B** |

*(If reporting Vulkan 1.2+, Mesa instead chains `VkPhysicalDeviceVulkan11Features` (`sType = 49`, 12 `VkBool32`), `VkPhysicalDeviceVulkan12Features` (`51`, 47 `VkBool32`), `VkPhysicalDeviceVulkan11Properties` (`50`, 15 fields), and `VkPhysicalDeviceVulkan12Properties` (`52`, 52 fields).)*

#### Memory, Sync, Resource, Descriptor, Pipeline, RenderPass & Command Structs

| Struct | `sType` | `_self` Wire Fields (in order) |
|---|---:|---|
| `VkMemoryAllocateInfo` | `5` | `allocationSize: u64`, `memoryTypeIndex: u32` (may chain `VkImportMemoryResourceInfoMESA` `1000384002`, `VkMemoryDedicatedAllocateInfo` `1000127001`, `VkExportMemoryAllocateInfo` `1000072002`, `VkMemoryAllocateFlagsInfo` `1000060000`) |
| `VkMemoryDedicatedAllocateInfo` | `1000127001` | `image: u64`, `buffer: u64` |
| `VkExportMemoryAllocateInfo` | `1000072002` | `handleTypes: u32` |
| `VkMemoryAllocateFlagsInfo` | `1000060000` | `flags: u32`, `deviceMask: u32` |
| `VkMemoryRequirements` | — | `size: u64`, `alignment: u64`, `memoryTypeBits: u32` (**20 B**) |
| `VkMemoryRequirements2` | `1000146003` | `memoryRequirements: VkMemoryRequirements` (**32 B** with `pNext = NULL`) |
| `VkBufferMemoryRequirementsInfo2` | `1000146000` | `buffer: u64` (**20 B**) |
| `VkImageMemoryRequirementsInfo2` | `1000146001` | `image: u64` (**20 B**) |
| `VkBindBufferMemoryInfo` | `1000157000` | `buffer: u64`, `memory: u64`, `memoryOffset: u64` (**36 B**) |
| `VkBindImageMemoryInfo` | `1000157001` | `image: u64`, `memory: u64`, `memoryOffset: u64` (**36 B**) |
| `VkFenceCreateInfo` | `8` | `flags: u32` (**16 B**) |
| `VkSemaphoreCreateInfo` | `9` | `flags: u32` (**16 B**) |
| `VkSemaphoreTypeCreateInfo` | `1000207002` | `semaphoreType: i32`, `initialValue: u64` (**24 B**) |
| `VkSemaphoreWaitInfo` | `1000207004` | `flags: u32`, `semaphoreCount: u32`, `pSemaphores: arr<semaphoreCount>(u64)`, `pValues: arr<semaphoreCount>(u64)` |
| `VkSemaphoreSignalInfo` | `1000207005` | `semaphore: u64`, `value: u64` (**28 B**) |
| `VkSubmitInfo` | `4` | `waitSemaphoreCount: u32`, `pWaitSemaphores: arr<waitSemaphoreCount>(u64)`, `pWaitDstStageMask: arr<waitSemaphoreCount>(u32)`, `commandBufferCount: u32`, `pCommandBuffers: arr<commandBufferCount>(u64)`, `signalSemaphoreCount: u32`, `pSignalSemaphores: arr<signalSemaphoreCount>(u64)` |
| `VkSubmitInfo2` | `1000314004` | `flags: u32`, `waitSemaphoreInfoCount: u32`, `pWaitSemaphoreInfos: arr<...>(VkSemaphoreSubmitInfo)`, `commandBufferInfoCount: u32`, `pCommandBufferInfos: arr<...>(VkCommandBufferSubmitInfo)`, `signalSemaphoreInfoCount: u32`, `pSignalSemaphoreInfos: arr<...>(VkSemaphoreSubmitInfo)` |
| `VkSemaphoreSubmitInfo` | `1000314005` | `semaphore: u64`, `value: u64`, `stageMask: u64`, `deviceIndex: u32` |
| `VkCommandBufferSubmitInfo` | `1000314006` | `commandBuffer: u64`, `deviceMask: u32` |
| `VkTimelineSemaphoreSubmitInfo` | `1000207003` | `waitSemaphoreValueCount: u32`, `pWaitSemaphoreValues: arr<...>(u64)`, `signalSemaphoreValueCount: u32`, `pSignalSemaphoreValues: arr<...>(u64)` |
| `VkBufferCreateInfo` | `12` | `flags: u32`, `size: u64`, `usage: u32`, `sharingMode: i32`, `queueFamilyIndexCount: u32`, `pQueueFamilyIndices: arr<queueFamilyIndexCount>(u32)` *(ignored -> `0u64` unless `sharingMode == CONCURRENT`)* |
| `VkImageCreateInfo` | `14` | `flags: u32`, `imageType: i32`, `format: i32`, `extent: VkExtent3D`, `mipLevels: u32`, `arrayLayers: u32`, `samples: u32`, `tiling: i32`, `usage: u32`, `sharingMode: i32`, `queueFamilyIndexCount: u32`, `pQueueFamilyIndices: arr<queueFamilyIndexCount>(u32)` *(ignored -> `0u64` unless `CONCURRENT`)*, `initialLayout: i32` |
| `VkImageViewCreateInfo` | `15` | `flags: u32`, `image: u64`, `viewType: i32`, `format: i32`, `components: VkComponentMapping` (`4 × i32`), `subresourceRange: VkImageSubresourceRange` (`aspectMask:u32, baseMipLevel:u32, levelCount:u32, baseArrayLayer:u32, layerCount:u32`) |
| `VkSamplerCreateInfo` | `31` | `flags: u32`, `magFilter: i32`, `minFilter: i32`, `mipmapMode: i32`, `addressModeU: i32`, `addressModeV: i32`, `addressModeW: i32`, `mipLodBias: f32`, `anisotropyEnable: u32`, `maxAnisotropy: f32`, `compareEnable: u32`, `compareOp: i32`, `minLod: f32`, `maxLod: f32`, `borderColor: i32`, `unnormalizedCoordinates: u32` |
| `VkDescriptorSetLayoutBinding` | — | `binding: u32`, `descriptorType: i32`, `descriptorCount: u32`, `stageFlags: u32`, `pImmutableSamplers: opt arr<descriptorCount>(u64)` |
| `VkDescriptorSetLayoutCreateInfo` | `32` | `flags: u32`, `bindingCount: u32`, `pBindings: arr<bindingCount>(VkDescriptorSetLayoutBinding)` |
| `VkDescriptorPoolSize` | — | `type: i32`, `descriptorCount: u32` (**8 B**) |
| `VkDescriptorPoolCreateInfo` | `33` | `flags: u32`, `maxSets: u32`, `poolSizeCount: u32`, `pPoolSizes: arr<poolSizeCount>(VkDescriptorPoolSize)` |
| `VkDescriptorSetAllocateInfo` | `34` | `descriptorPool: u64`, `descriptorSetCount: u32`, `pSetLayouts: arr<descriptorSetCount>(u64)` |
| `VkDescriptorImageInfo` | — | `sampler: u64`, `imageView: u64`, `imageLayout: i32` (**20 B**) |
| `VkDescriptorBufferInfo` | — | `buffer: u64`, `offset: u64`, `range: u64` (**24 B**) |
| `VkWriteDescriptorSet` | `35` | `dstSet: u64`, `dstBinding: u32`, `dstArrayElement: u32`, `descriptorCount: u32`, `descriptorType: i32`, `pImageInfo: opt arr<descriptorCount>(VkDescriptorImageInfo)`, `pBufferInfo: opt arr<descriptorCount>(VkDescriptorBufferInfo)`, `pTexelBufferView: opt arr<descriptorCount>(u64)` |
| `VkCopyDescriptorSet` | `36` | `srcSet: u64`, `srcBinding: u32`, `srcArrayElement: u32`, `dstSet: u64`, `dstBinding: u32`, `dstArrayElement: u32`, `descriptorCount: u32` |
| `VkShaderModuleCreateInfo` | `16` | `flags: u32`, `codeSize: u64` (`size_t`), `pCode: arr<codeSize / 4>(u32)` |
| `VkPushConstantRange` | — | `stageFlags: u32`, `offset: u32`, `size: u32` (**12 B**) |
| `VkPipelineLayoutCreateInfo` | `30` | `flags: u32`, `setLayoutCount: u32`, `pSetLayouts: arr<setLayoutCount>(u64)`, `pushConstantRangeCount: u32`, `pPushConstantRanges: arr<pushConstantRangeCount>(VkPushConstantRange)` |
| `VkSpecializationMapEntry` | — | `constantID: u32`, `offset: u32`, `size: u64` (`size_t`) (**16 B**) |
| `VkSpecializationInfo` | — | `mapEntryCount: u32`, `pMapEntries: arr<mapEntryCount>(VkSpecializationMapEntry)`, `dataSize: u64`, `pData: blob[dataSize]` |
| `VkPipelineShaderStageCreateInfo` | `18` | `flags: u32`, `stage: u32`, `module: u64`, `pName: cstr`, `pSpecializationInfo: opt ptr(VkSpecializationInfo)` |
| `VkComputePipelineCreateInfo` | `29` | `flags: u32`, `stage: VkPipelineShaderStageCreateInfo`, `layout: u64`, `basePipelineHandle: u64`, `basePipelineIndex: i32` |
| `VkGraphicsPipelineCreateInfo` | `28` | `flags: u32`, `stageCount: u32`, `pStages: arr<stageCount>(VkPipelineShaderStageCreateInfo)`, `pVertexInputState: opt ptr(...)`, `pInputAssemblyState: opt ptr(...)`, `pTessellationState: opt ptr(...)`, `pViewportState: opt ptr(...)`, `pRasterizationState: opt ptr(...)`, `pMultisampleState: opt ptr(...)`, `pDepthStencilState: opt ptr(...)`, `pColorBlendState: opt ptr(...)`, `pDynamicState: opt ptr(...)`, `layout: u64`, `renderPass: u64`, `subpass: u32`, `basePipelineHandle: u64`, `basePipelineIndex: i32` |
| `VkPipelineVertexInputStateCreateInfo` | `19` | `flags: u32`, `vertexBindingDescriptionCount: u32`, `pVertexBindingDescriptions: arr<...>(binding:u32, stride:u32, inputRate:i32)`, `vertexAttributeDescriptionCount: u32`, `pVertexAttributeDescriptions: arr<...>(location:u32, binding:u32, format:i32, offset:u32)` |
| `VkPipelineInputAssemblyStateCreateInfo` | `20` | `flags: u32`, `topology: i32`, `primitiveRestartEnable: u32` |
| `VkPipelineTessellationStateCreateInfo` | `21` | `flags: u32`, `patchControlPoints: u32` |
| `VkPipelineViewportStateCreateInfo` | `22` | `flags: u32`, `viewportCount: u32`, `pViewports: opt arr<viewportCount>(VkViewport)`, `scissorCount: u32`, `pScissors: opt arr<scissorCount>(VkRect2D)` |
| `VkPipelineRasterizationStateCreateInfo` | `23` | `flags: u32`, `depthClampEnable: u32`, `rasterizerDiscardEnable: u32`, `polygonMode: i32`, `cullMode: u32`, `frontFace: i32`, `depthBiasEnable: u32`, `depthBiasConstantFactor: f32`, `depthBiasClamp: f32`, `depthBiasSlopeFactor: f32`, `lineWidth: f32` |
| `VkPipelineMultisampleStateCreateInfo` | `24` | `flags: u32`, `rasterizationSamples: u32`, `sampleShadingEnable: u32`, `minSampleShading: f32`, `pSampleMask: opt arr<(rasterizationSamples + 31) / 32>(u32)`, `alphaToCoverageEnable: u32`, `alphaToOneEnable: u32` |
| `VkPipelineDepthStencilStateCreateInfo` | `25` | `flags: u32`, `depthTestEnable: u32`, `depthWriteEnable: u32`, `depthCompareOp: i32`, `depthBoundsTestEnable: u32`, `stencilTestEnable: u32`, `front: VkStencilOpState` (`7 × u32`), `back: VkStencilOpState` (`7 × u32`), `minDepthBounds: f32`, `maxDepthBounds: f32` |
| `VkPipelineColorBlendStateCreateInfo` | `26` | `flags: u32`, `logicOpEnable: u32`, `logicOp: i32`, `attachmentCount: u32`, `pAttachments: arr<attachmentCount>(VkPipelineColorBlendAttachmentState [8 × u32])`, `blendConstants: static_arr<4>(f32)` (`u64(4)` + 16 B) |
| `VkPipelineDynamicStateCreateInfo` | `27` | `flags: u32`, `dynamicStateCount: u32`, `pDynamicStates: arr<dynamicStateCount>(i32)` |
| `VkRenderPassCreateInfo` | `38` | `flags: u32`, `attachmentCount: u32`, `pAttachments: arr<...>(VkAttachmentDescription [9 × u32])`, `subpassCount: u32`, `pSubpasses: arr<...>(VkSubpassDescription)`, `dependencyCount: u32`, `pDependencies: arr<...>(VkSubpassDependency [7 × u32])` |
| `VkSubpassDescription` | — | `flags: u32`, `pipelineBindPoint: i32`, `inputAttachmentCount: u32`, `pInputAttachments: arr<...>(attachment:u32, layout:i32)`, `colorAttachmentCount: u32`, `pColorAttachments: arr<...>(...)`, `pResolveAttachments: opt arr<colorAttachmentCount>(...)`, `pDepthStencilAttachment: opt ptr(...)`, `preserveAttachmentCount: u32`, `pPreserveAttachments: arr<...>(u32)` |
| `VkRenderPassCreateInfo2` | `1000109004` | `flags: u32`, `attachmentCount: u32`, `pAttachments: arr<...>(VkAttachmentDescription2 [sType=1000109000])`, `subpassCount: u32`, `pSubpasses: arr<...>(VkSubpassDescription2 [sType=1000109002])`, `dependencyCount: u32`, `pDependencies: arr<...>(VkSubpassDependency2 [sType=1000109003])`, `correlatedViewMaskCount: u32`, `pCorrelatedViewMasks: arr<...>(u32)` |
| `VkFramebufferCreateInfo` | `37` | `flags: u32`, `renderPass: u64`, `attachmentCount: u32`, `pAttachments: arr<attachmentCount>(u64)` *(ignored -> `0u64` if `IMAGELESS_BIT`)*, `width: u32`, `height: u32`, `layers: u32` |
| `VkCommandPoolCreateInfo` | `39` | `flags: u32`, `queueFamilyIndex: u32` |
| `VkCommandBufferAllocateInfo` | `40` | `commandPool: u64`, `level: i32`, `commandBufferCount: u32` |
| `VkCommandBufferBeginInfo` | `42` | `flags: u32`, `pInheritanceInfo: opt ptr(VkCommandBufferInheritanceInfo [sType=41])` |
| `VkMemoryBarrier` | `46` | `srcAccessMask: u32`, `dstAccessMask: u32` |
| `VkBufferMemoryBarrier` | `44` | `srcAccessMask: u32`, `dstAccessMask: u32`, `srcQueueFamilyIndex: u32`, `dstQueueFamilyIndex: u32`, `buffer: u64`, `offset: u64`, `size: u64` |
| `VkImageMemoryBarrier` | `45` | `srcAccessMask: u32`, `dstAccessMask: u32`, `oldLayout: i32`, `newLayout: i32`, `srcQueueFamilyIndex: u32`, `dstQueueFamilyIndex: u32`, `image: u64`, `subresourceRange: VkImageSubresourceRange` |
| `VkDependencyInfo` | `1000314003` | `dependencyFlags: u32`, `memoryBarrierCount: u32`, `pMemoryBarriers: arr<...>(VkMemoryBarrier2 [sType=1000314000])`, `bufferMemoryBarrierCount: u32`, `pBufferMemoryBarriers: arr<...>(VkBufferMemoryBarrier2 [sType=1000314001])`, `imageMemoryBarrierCount: u32`, `pImageMemoryBarriers: arr<...>(VkImageMemoryBarrier2 [sType=1000314002])` |
| `VkBufferCopy` | — | `srcOffset: u64`, `dstOffset: u64`, `size: u64` (**24 B**) |
| `VkBufferImageCopy` | — | `bufferOffset: u64`, `bufferRowLength: u32`, `bufferImageHeight: u32`, `imageSubresource: VkImageSubresourceLayers` (`16 B`), `imageOffset: VkOffset3D` (`12 B`), `imageExtent: VkExtent3D` (`12 B`) (**56 B**) |
| `VkRenderPassBeginInfo` | `43` | `renderPass: u64`, `framebuffer: u64`, `renderArea: VkRect2D` (`16 B`), `clearValueCount: u32`, `pClearValues: arr<clearValueCount>(VkClearValue [32 B each])` |
| `VkSubpassBeginInfo` | `1000109005` | `contents: i32` |
| `VkSubpassEndInfo` | `1000109006` | *(empty `_self`)* |
| `VkViewport` | — | `x: f32`, `y: f32`, `width: f32`, `height: f32`, `minDepth: f32`, `maxDepth: f32` (**24 B**) |
| `VkRect2D` | — | `offset: VkOffset2D` (`x:i32, y:i32`), `extent: VkExtent2D` (`width:u32, height:u32`) (**16 B**) |

---

## 5. Mapping to MakepadOS `os/gpu_exec` (`GpuWorker` & `VkExec`)

[PROVISIONAL] The clean-room Venus decoder in `os/vm/virtio_gpu_venus` owns one `os/gpu_exec::GpuWorker` per isolated guest Vulkan context (`os/gpu_exec/src/worker.rs`, `os/gpu_exec/src/exec.rs`). No host pointer, GPU virtual address (`GpuMem::va`), or host kernel address (`HostPages::kva` / `HostPages::bus`) is ever serialized into any Venus reply.

| Venus Wire Entity / Command | Host Decoder State (`virtio_gpu_venus`) | `os/gpu_exec` Operation / Type | Isolation & Safety Invariant |
|---|---|---|---|
| Guest `vn_object_id: u64` & `ring: u64` | Per-VM `HashMap<u64, Handle>` (or per-type table) | `os/gpu_exec::Handle` (generational `(gen << 32) \| idx` slab handle) | Guest IDs are untrusted lookup keys; unknown/duplicate/0 IDs return error or set `FATAL_BIT`. Host addresses never cross back to guest. |
| `vkAllocateMemory` (`HOST_VISIBLE \| HOST_COHERENT`) + `RESOURCE_CREATE_BLOB(blob_id = mem_id)` | Binds `mem_id -> (Handle, HostPages)` and exposes pages in guest PCI SHM BAR (`VIRTGPU_BLOB_MEM_HOST3D`) | `GpuOp::AllocateMemory { len, align, place: Placement::HostVisible }` | Only `HostVisible` allocations may be mapped into the guest SHM aperture; `Placement::Device` rejects `RESOURCE_CREATE_BLOB` mapping. `GpuContext::free` defers page reclamation until context teardown/TLB invalidation. |
| `vkAllocateMemory` (`DEVICE_LOCAL`) | `mem_id -> Handle` (no SHM mapping) | `GpuOp::AllocateMemory { len, align, place: Placement::Device }` | Strictly bounded by `GpuContext::budget()`; never mappable by guest CPU. |
| `vkCreateBuffer` / `vkBindBufferMemory[2]` / `vkDestroyBuffer` | `buf_id -> Handle`; `vkGetBufferMemoryRequirements2` uses `GpuCaps::buffer_alignment` and reports `prefers/requiresDedicatedAllocation = 0` | `GpuOp::CreateBuffer`, `GpuOp::BindBufferMemory`, `GpuOp::DestroyBuffer` | Buffer usage flags map to `BufferUsage::{TRANSFER_SRC, TRANSFER_DST, STORAGE, UNIFORM, VERTEX, INDEX}`. |
| `vkCreateImage` / `vkBindImageMemory[2]` / `vkCreateImageView` / `vkCreateSampler` | `img_id -> Handle`; `view_id -> img_id` (validates 2D single-mip/layer); `sampler_id -> Handle` | `GpuOp::CreateImage(ImageCreateInfo)`, `GpuOp::BindImageMemory`, `GpuOp::CreateSampler(SamplerCreateInfo)` | Supported formats map to `ImageFormat::{Rgba8, Bgra8, D32F}`; row pitch defaults to `align(width * 4, max(buffer_alignment, 256))`. |
| `vkCreateShaderModule` | `mod_id -> Handle` | `GpuOp::CreateShaderModule(Arc<[u32]>)` | Validates `codeSize > 0` and `codeSize % 4 == 0`; SPIR-V parsed and validated into `IrModule` on host shader pool. |
| `vkCreateDescriptorSetLayout` / `vkCreateDescriptorPool` / `vkAllocateDescriptorSets` / `vkUpdateDescriptorSets` | Pool tracks owned set IDs (for `vkResetDescriptorPool` / `vkDestroyDescriptorPool` bulk free); translates `VkDescriptorImageInfo { imageView, sampler }` via `view_id -> img_handle` | `GpuOp::CreateDescriptorSetLayout`, `GpuOp::AllocateDescriptorSet`, `GpuOp::UpdateDescriptor { set, write }`, `GpuOp::FreeDescriptorSet` | Maps `STORAGE_BUFFER[_DYNAMIC]`, `UNIFORM_BUFFER[_DYNAMIC]`, and `COMBINED_IMAGE_SAMPLER` onto `DescriptorType`. |
| `vkCreatePipelineLayout` / `vkCreateComputePipelines` / `vkCreateGraphicsPipelines` | Merges push constant ranges into `Option<PushRange>`; translates vertex bindings/attributes into `DrawVertexLayout` and raster/depth/blend state into `GraphicsPipelineDesc` | `GpuOp::CreatePipelineLayout`, `GpuOp::CreateComputePipeline`, `GpuOp::CreateGraphicsPipeline` | `os/gpu_exec` compiles SPIR-V -> native ISA on `ShaderPool` and validates descriptor bindings and push ranges at creation time. |
| `vkCreateRenderPass[2]` / `vkCreateFramebuffer` | Lightweight decoder metadata tables (`rp_id -> attachment load/clear ops`, `fb_id -> color + optional depth image handles`) | Resolved at `vkCmdBeginRenderPass[2]` into `RecordCmd::BeginRenderPass { color, depth, clear }` | Avoids host-side render-pass objects in `VkExec`; decodes `VkClearValue` raw `[u32; 4]` words into `Clear { color, depth }` using attachment load ops. |
| `vkCreateCommandPool` / `vkAllocateCommandBuffers` / `vkBeginCommandBuffer` / `vkCmd*` / `vkEndCommandBuffer` | Pool tracks owned cmd IDs; decoder accumulates `Vec<RecordCmd>` between `Begin` and `End`, converting `VkBufferImageCopy` (`bufferRowLength`, `imageOffset`, `imageExtent`) into `(offset, row_pitch, rect)` | `GpuOp::CreateCommandBuffer`, `GpuOp::Record { cmd, commands: Arc<[RecordCmd]> }`, `GpuOp::DestroyCommandBuffer` | `vkCmdPipelineBarrier[2]` maps to `RecordCmd::Barrier`; `vkCmdBindVertexBuffers` uses pipeline strides recorded from `DrawVertexLayout`. Rejected recordings leave no executable prefix. |
| `vkQueueSubmit[2]` + `controlq` `vkWaitRingSeqnoMESA(ring_idx)` | Ring enqueues `GpuOp::Submit { commands, fence }` (correlating request `id` with `ring_idx` timeline); `controlq` fence waits for `GpuResponse::Submit(SubmitOutcome::Submitted(seq))` | `GpuOp::Submit { commands, fence }` -> `GpuReply::Submit(SubmitOutcome::Submitted(seq))` | `GpuWorker` returns `Submitted(seq)` only when the hardware GPU retires `seq`, which signals the guest's `virtio-gpu` `controlq` fence / `drm_syncobj` via IRQ. `SubmitOutcome::RingFull` triggers backpressure retry without arming hang deadlines. |
| Legacy `vkCreateFence` / `vkResetFences` / `vkGetFenceStatus` / `vkWaitForFences` | `fence_id -> Handle` | `GpuOp::CreateFence`, `GpuOp::ResetFence`, `GpuOp::FenceStatus`, `GpuOp::WaitFence`, `GpuOp::DestroyFence` | Preserves compatibility with non-timeline clients and `vtest`; modern Mesa uses `ring_idx` syncobjs instead. |
| GPU fault / hang watchdog (`GpuError::ContextLost(fault)`) | Sets `VK_RING_STATUS_FATAL_BIT_MESA` on all rings of the VM context, completes pending `controlq` fences, tears down worker | `GpuOp::Shutdown` / `Teardown { reclaimed_bytes, quarantined_bytes }` | Fault is strictly contained to the offending VM; host MakepadOS display, WM, and other VMs remain unaffected. |

---

## Open Unknowns & Active RE Frontier

- [PROVISIONAL] **Host-visible memory mode selection (`use_guest_vram = 0` vs `1`):** Both `HOST3D` dynamic SHM mapping (`use_guest_vram = 0`) and guest-allocated SHM heap (`use_guest_vram = 1` + `VkImportMemoryResourceInfoMESA`) are specified above. Live Linux guest testing against MakepadOS's `virtio-gpu` PCI SHM BAR allocator is required to verify which mode achieves lowest map latency and cleanly supports both 4 KiB x86-64 and 16 KiB Apple Silicon host pages (`VIRTGPU_PARAM_BLOB_ALIGNMENT`).
- [UNKNOWN] **Distro Mesa version variance (`vk_xml_version` & `vk_extension_mask1`):** Exact behavior of older distro-packaged `libvulkan_virtio.so` (Mesa 24.x/25.x) when the host advertises `vk_xml_version = 0x0040_1000` (1.1.0) and `vk_mesa_venus_protocol_spec_version = 1` vs `2` needs live guest boot verification to confirm zero unexpected `pNext` structs or assertions.
- [UNKNOWN] **Device-only `VkSemaphore` cross-submit ordering:** `os/gpu_exec::VkExec` currently executes on a single ordered per-context queue timeline. If multi-queue `VkSemaphore` wait/signal dependencies or timeline semaphores (`vkWaitSemaphores`/`vkSignalSemaphore`) are needed by guest test suites, host-side queue-to-queue dependency tracking in `os/gpu_exec` or `virtio_gpu_venus` will need to be designed and validated.
- [UNKNOWN] **WSI / DMA-BUF scanout extension path:** Extending the bring-up subset to advertise `VK_EXT_external_memory_dma_buf` and `VK_EXT_image_drm_format_modifier` for zero-copy Linux GUI window compositing into MakepadOS WM awaits Phase 3 milestone completion.

## Revision Log

- 2026-12-13 · r1 · Initial Stage-A clean-room specification covering `virgl_renderer_capset_venus`, `VK_EXT_command_serialization` wire encoding, `VK_MESA_venus_protocol` v1.1.3 ring/transport commands, core Vulkan 1.x bring-up command/struct layouts, and `os/gpu_exec` mapping.
