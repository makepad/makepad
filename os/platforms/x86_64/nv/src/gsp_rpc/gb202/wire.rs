//! GB202 R570.144 copy and Falcon channel payloads (nvidia.gb202-gsp r20).
//! Offsets are relative to the start of each parameter block or raw RPC.

use super::{le32, NvError, PAGE};
use crate::gsp_rpc::{put32, put64};
use crate::regs::{NV01_MEMORY_LIST_FBMEM, NV01_MEMORY_LIST_SYSTEM};

// R570.144 subdevice controls, nvidia.gb202-clocks-perf §2–3.
pub(crate) const PERF_GET_CURRENT_PSTATE: u32 = 0x2080_2068;
pub(crate) const PERF_GET_POWERSTATE: u32 = 0x2080_205a;
pub(crate) const PERF_SET_POWERSTATE: u32 = 0x2080_205b;
pub(crate) const PERF_BOOST: u32 = 0x2080_200a;
pub(crate) const PERF_NOTIFY_VIDEOEVENT: u32 = 0x2080_205d;
pub(crate) const STREAM_4K_START: u32 = 5;
pub(crate) const STREAM_4K_STOP: u32 = 6;

/// BOOST_TO_MAX with CUDA disabled. Zero seconds clears this client's floor.
pub(crate) fn perf_boost(duration_secs: u32) -> [u8; 8] {
    let mut params = [0; 8];
    if duration_secs != 0 {
        params[0] = 2;
        params[4..].copy_from_slice(&duration_secs.min(300).to_le_bytes());
    }
    params
}

/// NV0000_ALLOC_PARAMETERS for a kernel client.
pub(crate) fn root(client: u32) -> [u8; 72] {
    let mut p = [0; 72];
    p[..4].copy_from_slice(&client.to_le_bytes());
    p[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    p[8..18].copy_from_slice(b"makepad-os");
    p
}

/// NV_VASPACE_ALLOCATION_PARAMETERS for a new address space.
pub(crate) fn vaspace(size: u64, base: u64, flags: u32) -> [u8; 48] {
    let mut p = [0; 48];
    p[4..8].copy_from_slice(&flags.to_le_bytes());
    p[8..16].copy_from_slice(&size.to_le_bytes());
    p[40..48].copy_from_slice(&base.to_le_bytes());
    p
}

pub(super) const PDB_SYSMEM_COH: u32 = 1;

/// Bind both root entries by hVASpace. Only the aperture goes in flags.
pub(crate) fn set_page_directory(pgd: u64, vaspace: u32) -> [u8; 32] {
    let mut p = [0; 32];
    p[..8].copy_from_slice(&pgd.to_le_bytes());
    p[8..12].copy_from_slice(&2u32.to_le_bytes());
    p[12..16].copy_from_slice(&PDB_SYSMEM_COH.to_le_bytes());
    p[16..20].copy_from_slice(&vaspace.to_le_bytes());
    // chId, subDeviceId and pasid remain zero.
    p
}

pub(crate) fn unset_page_directory(vaspace: u32) -> [u8; 8] {
    let mut p = [0; 8];
    p[..4].copy_from_slice(&vaspace.to_le_bytes());
    p
}

#[derive(Clone, Copy)]
pub(crate) enum MemoryList {
    System,
    SystemUncached,
    Framebuffer,
}

impl MemoryList {
    /// Class, NVOS02 flags and PTE kind for each supported registration.
    pub(crate) fn fields(self) -> (u32, u32, u32) {
        match self {
            Self::System => (NV01_MEMORY_LIST_SYSTEM, 0x4000_1010, 0),
            Self::SystemUncached => (NV01_MEMORY_LIST_SYSTEM, 0x4000_0010, 0),
            // The 16 explicit PFNs use NONCONTIGUOUS even for adjacent VRAM pages.
            Self::Framebuffer => (NV01_MEMORY_LIST_FBMEM, 0x4000_0210, 6),
        }
    }
}

/// ALLOC_MEMORY v13.01. The flat descriptor length is 16 bits even
/// though the page count is a full dword.
pub(crate) fn alloc_memory(client: u32, device: u32, memory: u32, list: MemoryList, phys: u64, len: usize) -> Result<Vec<u8>, NvError> {
    if phys == 0 || phys % PAGE as u64 != 0 || len == 0 || len % PAGE != 0 || phys.checked_add(len as u64).is_none() {
        return Err(NvError::InvalidArg("invalid R570 physical page list"));
    }
    let (class, flags, format) = list.fields();
    let pages = u16::try_from(len / PAGE).map_err(|_| NvError::InvalidArg("R570 PFN list exceeds flat descriptor"))?;
    let mut p = Vec::with_capacity(56 + usize::from(pages) * 8);
    for word in [client, device, memory, class, flags, 0, format, 0] {
        put32(&mut p, word);
    }
    put64(&mut p, len as u64);
    put32(&mut p, u32::from(pages));
    put32(&mut p, 0); // +44 aligns pte_desc to 8 bytes
    put32(&mut p, u32::from(pages) << 16);
    put32(&mut p, 0); // +52 aligns the first PFN to 8 bytes
    for i in 0..pages {
        put64(&mut p, (phys >> 12) + u64::from(i));
    }
    Ok(p)
}

/// NV_CTXSHARE_ALLOCATION_PARAMETERS with default flags and subcontext ID.
pub(crate) fn context_share(vaspace: u32) -> [u8; 12] {
    let mut p = [0; 12];
    p[..4].copy_from_slice(&vaspace.to_le_bytes());
    p
}

/// Physical channel backing in coherent system memory.
#[derive(Clone, Copy)]
pub struct ChannelMemory {
    pub instance: u64,
    pub userd: u64,
    pub methods: u64,
    /// Exact CE fault method buffer size before rounding the DMA allocation.
    pub method_bytes: u32,
}

#[derive(Clone, Copy)]
pub enum ChannelParent {
    Device { device: u32, vaspace: u32 },
    Group { group: u32, context: u32 },
}

/// R570 reserves hardware channel zero. The first client owns one USERD slot.
pub const FIRST_HW_CHID: u32 = 1;
/// Both channel and TSG schedule take two NvBools. Always submit the runlist.
pub const SCHEDULE_ENABLE: [u8; 2] = [1, 0];
pub const SCHEDULE_DISABLE: [u8; 2] = [0, 0];

/// GB202 requires the runlist enable bit. The RM channel reply's cid is
/// a software identifier and cannot be used as the hardware vector.
pub const fn work_submit_token(runlist_id: u32, hw_chid: u32) -> u32 {
    0x4000_0000 | ((runlist_id & 0x3fff) << 16) | (hw_chid & 0xffff)
}

/// V570 NV_CHANNEL_ALLOC_PARAMS with all four physical descriptors.
pub(crate) fn channel(
    memory: ChannelMemory, ring_va: u64, parent: ChannelParent, engine: u32, admin: bool,
) -> [u8; 368] {
    channel_with_chid(memory, ring_va, parent, engine, FIRST_HW_CHID, admin)
}

/// V570 NV_CHANNEL_ALLOC_PARAMS pinning a caller-selected hardware `hw_chid` (`>= 1`).
pub(crate) fn channel_with_chid(
    memory: ChannelMemory, ring_va: u64, parent: ChannelParent, engine: u32, hw_chid: u32, admin: bool,
) -> [u8; 368] {
    let mut p = [0; 368];
    p[8..16].copy_from_slice(&ring_va.to_le_bytes());
    p[16..20].copy_from_slice(&128u32.to_le_bytes());
    let flags = (1 << 21) | ((hw_chid / 8) << 12) | ((hw_chid % 8) << 8)
        | (u32::from(admin) << 5);
    p[0x14..0x18].copy_from_slice(&flags.to_le_bytes());
    // hParent alone names the TSG. hPhysChannelGroup stays zero on both paths.
    match parent {
        ChannelParent::Group { context, .. } => p[24..28].copy_from_slice(&context.to_le_bytes()),
        ChannelParent::Device { vaspace, .. } => p[28..32].copy_from_slice(&vaspace.to_le_bytes()),
    }
    p[128..132].copy_from_slice(&engine.to_le_bytes());
    for (off, base, size) in [
        (0x90, memory.instance, 0x1000),
        (0xa8, memory.userd, 0x200),
        (0xc0, memory.instance, 0x200), // RAMFC shares the start of the instance page.
        (0xd8, memory.methods, u64::from(memory.method_bytes)),
    ] {
        p[off..off + 8].copy_from_slice(&base.to_le_bytes());
        p[off + 8..off + 16].copy_from_slice(&size.to_le_bytes());
        p[off + 16..off + 20].copy_from_slice(&1u32.to_le_bytes()); // SYSMEM, cacheAttrib stays CACHED (0).
    }
    let internal = (1 << 2) | (1 << 4) | u32::from(admin); // no error or ECC notifier
    p[0xf4..0xf8].copy_from_slice(&internal.to_le_bytes());
    p
}

pub(crate) fn bind(engine_type: u32) -> [u8; 4] {
    engine_type.to_le_bytes()
}

const ENGINE_SLOTS: usize = 84;
pub(crate) const ENGINES_BYTES: usize = 4 + 4 * ENGINE_SLOTS;

/// Three parallel arrays of engine types, runlist PRI bases and runlist IDs.
pub(super) const RUNLIST_QUERY: u32 = 0x2080_0179;
const RUNLIST_BYTES: usize = 3 * ENGINE_SLOTS * 4;

pub(super) fn runlist_query(engine_type: u32) -> [u8; RUNLIST_BYTES] {
    let mut params = [0; RUNLIST_BYTES];
    params[..4].copy_from_slice(&engine_type.to_le_bytes());
    params
}

pub(super) fn runlist_id(reply: &[u8]) -> Result<u32, NvError> {
    if reply.len() != RUNLIST_BYTES {
        return Err(NvError::FirmwareBad("invalid R570 runlist table size"));
    }
    Ok(le32(reply, 2 * ENGINE_SLOTS * 4))
}

/// GET_ENGINES_V2. Entries after engineCount may contain stale IDs.
pub(crate) fn copy_engine(reply: &[u8]) -> Result<u32, NvError> {
    if reply.len() != ENGINES_BYTES || le32(reply, 0) as usize > ENGINE_SLOTS {
        return Err(NvError::FirmwareBad("invalid R570 GET_ENGINES_V2 table"));
    }
    (0..le32(reply, 0) as usize).map(|i| le32(reply, 4 + i * 4))
        .find(|id| (0x09..=0x12).contains(id))
        .ok_or(NvError::FirmwareBad("R570 GET_ENGINES_V2 reports no COPY engine"))
}

/// R570.144 `RM_ENGINE_TYPE_NVENC0..=NVENC3` used in `0x20801112` `engineData[2]`.
/// Distinct from `NV2080_ENGINE_TYPE_NVENC0..3` (`0x1b, 0x1c, 0x1d, 0x3f`).
pub(crate) const fn rm_engine_type_for_nvenc(instance: u32) -> Option<u32> {
    if instance < 4 { Some(0x25 + instance) } else { None }
}

const FALCON_TABLE_SLOTS: usize = 64;
const FALCON_ENTRY_BYTES: usize = 20;
pub(crate) const CONSTRUCTED_FALCON_INFO_BYTES: usize = 4 + FALCON_TABLE_SLOTS * FALCON_ENTRY_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConstructedFalconInfo {
    pub eng_desc: u32,
    pub ctx_attr: u32,
    pub ctx_buffer_size: u32,
    pub addr_space_list: u32,
    pub register_base: u32,
}

/// Parse all constructed Falcon entries from
/// `NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO` (`0x208001b0`, 1,284 B).
pub(crate) fn parse_constructed_falcons(reply: &[u8]) -> Result<Vec<ConstructedFalconInfo>, NvError> {
    if reply.len() != CONSTRUCTED_FALCON_INFO_BYTES {
        return Err(NvError::FirmwareBad("invalid R570 constructed falcon table size"));
    }
    let count = le32(reply, 0) as usize;
    if count > FALCON_TABLE_SLOTS {
        return Err(NvError::FirmwareBad("invalid R570 constructed falcon count"));
    }
    let mut out = Vec::with_capacity(count);
    for entry in reply[4..].chunks_exact(FALCON_ENTRY_BYTES).take(count) {
        out.push(ConstructedFalconInfo {
            eng_desc: le32(entry, 0),
            ctx_attr: le32(entry, 4),
            ctx_buffer_size: le32(entry, 8),
            addr_space_list: le32(entry, 12),
            register_base: le32(entry, 16),
        });
    }
    Ok(out)
}

/// Parse `NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO` (`0x208001b0`, 1,284 B)
/// and locate the entry matching `eng_desc` from `0x20801112` `engineData[4]`.
#[cfg(test)]
pub(crate) fn constructed_falcon_info(reply: &[u8], eng_desc: u32) -> Result<ConstructedFalconInfo, NvError> {
    parse_constructed_falcons(reply)?
        .into_iter()
        .find(|info| info.eng_desc == eng_desc)
        .ok_or(NvError::FirmwareBad("R570 constructed falcon table omits engine"))
}

/// `NV2080_CTRL_CMD_GPU_PROMOTE_CTX` (`0x2080012b`, 560 B) for single-buffer
/// Falcon engines (`entryCount = 0`, top-level `virtAddress` and `size`).
pub(crate) fn promote_ctx(
    engine_type: u32, client: u32, chid: u32, channel: u32, virt_address: u64, size: u64,
) -> [u8; 560] {
    let mut p = [0; 560];
    p[0x00..0x04].copy_from_slice(&engine_type.to_le_bytes());
    p[0x04..0x08].copy_from_slice(&client.to_le_bytes());
    p[0x08..0x0c].copy_from_slice(&chid.to_le_bytes());
    p[0x0c..0x10].copy_from_slice(&client.to_le_bytes());
    p[0x10..0x14].copy_from_slice(&channel.to_le_bytes());
    // hVirtMemory (+0x14) stays zero for externally managed NV_MMU_VER3 VASpace.
    p[0x18..0x20].copy_from_slice(&virt_address.to_le_bytes());
    p[0x20..0x28].copy_from_slice(&size.to_le_bytes());
    // entryCount (+0x28), pad (+0x2c), and promoteEntry[16] (+0x30..0x230) stay zero.
    p
}

/// R570.144 `NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO` (`0x20800a32`).
/// 8 GR engine slots * 26 context buffer IDs * 8 bytes = 1,664 bytes.
pub(crate) const GR_CTXBUF_INFO_BYTES: usize = 8 * 26 * 8;
pub(crate) const GR_MAIN_SUBCTX_HEADER_BYTES: u32 = 64 * PAGE as u32;
pub(crate) const PROMOTE_CTX_PHYS_ATTR_CONTIG_VRAM: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GrCtxBufSpec {
    pub query_idx: usize,
    pub buffer_id: u16,
    pub global: bool,
    pub init: bool,
    pub ro: bool,
    pub golden_only: bool,
    pub alloc_size: u64,
    pub va_align: u64,
}

/// Parse GR0's context buffer sizes and alignments from `0x20800a32` (1,664 B),
/// per `nvidia.gb202-compute-3d` r1 Section 1.2.
pub(crate) fn parse_gr_ctxbuf_info(reply: &[u8]) -> Result<Vec<GrCtxBufSpec>, NvError> {
    if reply.len() != GR_CTXBUF_INFO_BYTES {
        return Err(NvError::FirmwareBad("invalid R570 GR context buffer table size"));
    }
    const TABLE: [(usize, u16, bool, bool, bool); 8] = [
        (0x00, 0, false, true, false),  // MAIN
        (0x10, 2, false, true, false),  // PATCH
        (0x11, 3, true, false, false),  // BUFFER_BUNDLE_CB
        (0x0d, 4, true, false, false),  // PAGEPOOL
        (0x13, 5, true, false, false),  // ATTRIBUTE_CB
        (0x14, 6, true, false, false),  // RTV_CB_GLOBAL
        (0x17, 9, true, true, false),   // FECS_EVENT
        (0x18, 10, true, true, true),   // PRIV_ACCESS_MAP
    ];
    let mut out = Vec::with_capacity(9);
    for (query_idx, buffer_id, global, init, ro) in TABLE {
        let off = query_idx * 8;
        let raw_size = le32(reply, off);
        let raw_align = le32(reply, off + 4);
        if raw_size == 0 {
            continue;
        }
        let base_size = u64::from(raw_size).next_multiple_of(PAGE as u64);
        let alloc_size = if buffer_id == 0 {
            base_size + u64::from(GR_MAIN_SUBCTX_HEADER_BYTES)
        } else {
            base_size
        };
        let page_align = if alloc_size >= (2 << 20) {
            2u64 << 20
        } else if alloc_size >= (64 << 10) {
            64u64 << 10
        } else {
            PAGE as u64
        };
        let queried_align = u64::from(raw_align).max(PAGE as u64);
        let va_align = if buffer_id == 5 {
            alloc_size.next_power_of_two().max(queried_align).max(page_align)
        } else {
            queried_align.max(page_align)
        };
        out.push(GrCtxBufSpec {
            query_idx, buffer_id, global, init, ro, golden_only: false, alloc_size, va_align,
        });
        if buffer_id == 10 {
            // Synthesize UNRESTRICTED_PRIV_ACCESS_MAP (bufferId = 11) for golden init.
            out.push(GrCtxBufSpec {
                query_idx, buffer_id: 11, global: true, init: true, ro: true,
                golden_only: true, alloc_size, va_align,
            });
        }
    }
    if !out.iter().any(|s| s.buffer_id == 0) {
        return Err(NvError::FirmwareBad("R570 GR context buffer table omits MAIN"));
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PromoteCtxEntry {
    pub gpu_phys_addr: u64,
    pub gpu_virt_addr: u64,
    pub size: u64,
    pub phys_attr: u32,
    pub buffer_id: u16,
    pub initialize: bool,
    pub nonmapped: bool,
}

/// Multi-entry `NV2080_CTRL_CMD_GPU_PROMOTE_CTX` (`0x2080012b`, 560 B) for GR0
/// golden and user channels (`nvidia.gb202-gsp` r20 header + `gb202-compute-3d` r1 entries).
pub(crate) fn promote_ctx_entries(
    engine_type: u32, client: u32, chid: u32, channel: u32, entries: &[PromoteCtxEntry],
) -> Result<[u8; 560], NvError> {
    if entries.is_empty() || entries.len() > 16 {
        return Err(NvError::InvalidArg("invalid GR PROMOTE_CTX entry count"));
    }
    let mut p = [0u8; 560];
    p[0x00..0x04].copy_from_slice(&engine_type.to_le_bytes());
    p[0x04..0x08].copy_from_slice(&client.to_le_bytes());
    p[0x08..0x0c].copy_from_slice(&chid.to_le_bytes());
    p[0x0c..0x10].copy_from_slice(&client.to_le_bytes());
    p[0x10..0x14].copy_from_slice(&channel.to_le_bytes());
    p[0x28..0x2c].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    for (k, e) in entries.iter().enumerate() {
        let base = 0x30 + k * 0x20;
        p[base..base + 8].copy_from_slice(&e.gpu_phys_addr.to_le_bytes());
        p[base + 8..base + 16].copy_from_slice(&e.gpu_virt_addr.to_le_bytes());
        p[base + 16..base + 24].copy_from_slice(&e.size.to_le_bytes());
        p[base + 24..base + 28].copy_from_slice(&e.phys_attr.to_le_bytes());
        p[base + 28..base + 30].copy_from_slice(&e.buffer_id.to_le_bytes());
        p[base + 30] = u8::from(e.initialize);
        p[base + 31] = u8::from(e.nonmapped);
    }
    Ok(p)
}

pub(crate) fn tpc_info_req(gpc_id: u32) -> [u8; 8] {
    let mut p = [0u8; 8];
    p[..4].copy_from_slice(&gpc_id.to_le_bytes());
    p
}

/// `NV2080_CTRL_CMD_GPU_EVICT_CTX` (`0x2080012c`, 20 B).
/// Direct bare-metal channels rely on `FREE(0xcfb7)` -> `FREE(0xca6f)` directly (`gb202-gsp` r21).
#[cfg(test)]
pub(crate) fn evict_ctx(engine_type: u32, client: u32, chid: u32, channel: u32) -> [u8; 20] {
    let mut p = [0; 20];
    p[0x00..0x04].copy_from_slice(&engine_type.to_le_bytes());
    p[0x04..0x08].copy_from_slice(&client.to_le_bytes());
    p[0x08..0x0c].copy_from_slice(&chid.to_le_bytes());
    p[0x0c..0x10].copy_from_slice(&client.to_le_bytes());
    p[0x10..0x14].copy_from_slice(&channel.to_le_bytes());
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    // Check the entire record, including reserved fields and tail padding.
    fn check_words(bytes: &[u8], len: usize, fields: &[(usize, u32)]) {
        assert_eq!(bytes.len(), len);
        let mut expected = vec![0; len];
        for &(off, word) in fields {
            expected[off..off + 4].copy_from_slice(&word.to_le_bytes());
        }
        assert_eq!(bytes, expected);
    }

    #[test]
    fn kernel_client_and_vaspace_ownership() {
        let client = root(0xc1d0_0001);
        assert_eq!(client.len(), 72);
        assert_eq!(&client[..8], &[1, 0, 0xd0, 0xc1, 255, 255, 255, 255]);
        assert_eq!(&client[8..19], b"makepad-os\0");
        assert_eq!(&client[19..], &[0; 53]);
        for flags in [8, 0] {
            check_words(&vaspace(0x10_2000_0000, 0x1_0010_0000, flags), 48, &[
                (4, flags), (8, 0x2000_0000), (12, 0x10), (40, 0x10_0000), (44, 1),
            ]);
        }
    }

    #[test]
    fn set_and_unset_coherent_page_directory_by_vaspace() {
        check_words(&set_page_directory(0x1234_5678_9000, 23), 32, &[
            (0, 0x5678_9000), (4, 0x1234), (8, 2), (12, 1), (16, 23),
        ]);
        check_words(&unset_page_directory(23), 8, &[(0, 23)]);
    }

    #[test]
    fn fbmem_registers_sixteen_physical_pfns_with_generic_kind() {
        for (addr, first) in [(0x0200_0000, 0x2000), (0x0210_0000, 0x2100)] {
            let list = alloc_memory(1, 2, 3, MemoryList::Framebuffer, addr, 65536).unwrap();
            let mut fields = vec![
                (0, 1), (4, 2), (8, 3), (12, 0x82), (16, 0x4000_0210), (24, 6),
                (32, 0x10000), (40, 16), (48, 0x0010_0000),
            ];
            for i in 0..16 { fields.push((56 + i * 8, first + i as u32)); }
            check_words(&list, 184, &fields);
        }
    }

    #[test]
    fn sysmem_retry_changes_only_the_coherency_flag() {
        for (pages, size) in [(1u32, 64), (16, 184)] {
            let len = pages as usize * 4096;
            let mut cached = alloc_memory(1, 2, 3, MemoryList::System, 0x0200_0000, len).unwrap();
            let uncached = alloc_memory(1, 2, 3, MemoryList::SystemUncached, 0x0200_0000, len).unwrap();
            let mut fields = vec![
                (0, 1), (4, 2), (8, 3), (12, 0x81), (16, 0x4000_1010),
                (32, pages * 4096), (40, pages), (48, pages << 16),
            ];
            for i in 0..pages { fields.push((56 + i as usize * 8, 0x2000 + i)); }
            check_words(&cached, size, &fields);
            cached[16..20].copy_from_slice(&0x4000_0010u32.to_le_bytes());
            assert_eq!(uncached, cached);
        }
    }

    #[test]
    fn flat_pfn_array_preserves_high_bits_and_rejects_bad_extents() {
        let list = alloc_memory(1, 2, 3, MemoryList::System, 0xfff_ffff_f000, 3 * 4096).unwrap();
        check_words(&list, 80, &[
            (0, 1), (4, 2), (8, 3), (12, 0x81), (16, 0x4000_1010), (32, 12288), (40, 3),
            (48, 0x0003_0000), (56, u32::MAX), (68, 1), (72, 1), (76, 1),
        ]);
        for (addr, len) in [(0, 4096), (0x1001, 4096), (4096, 0), (4096, 4095),
            (u64::MAX - 4095, 4096), (4096, 65536 * 4096)]
        {
            for list in [MemoryList::System, MemoryList::Framebuffer] {
                assert!(alloc_memory(1, 2, 3, list, addr, len).is_err());
            }
        }
    }

    fn check_physical_channel(parent: ChannelParent, vaspace: u32, context: u32) {
        for (admin, privilege) in [(false, 0), (true, 1)] {
            for method_bytes in [0x3123, 0x4_5678] {
                let memory = ChannelMemory {
                    instance: 0x1_0010_0000,
                    userd: 0x2_0020_0000,
                    methods: 0x3_0030_0000,
                    method_bytes,
                };
                check_words(&channel(memory, 0x34_5678_9000, parent, 0x11, admin), 0x170, &[
                    (8, 0x5678_9000), (12, 0x34), (16, 128), (0x14, 0x0020_0100 | (privilege << 5)),
                    (24, context), (28, vaspace), (128, 0x11),
                    (0x90, 0x10_0000), (0x94, 1), (0x98, 0x1000), (0xa0, 1),
                    (0xa8, 0x20_0000), (0xac, 2), (0xb0, 0x0200), (0xb8, 1),
                    (0xc0, 0x10_0000), (0xc4, 1), (0xc8, 0x0200), (0xd0, 1),
                    (0xd8, 0x30_0000), (0xdc, 3), (0xe0, method_bytes), (0xe8, 1),
                    (0xf0, 0), (0xf4, 0x14 | privilege),
                ]);
            }
        }
    }

    #[test]
    fn v570_device_channel_leaves_group_and_context_zero() {
        let parent = ChannelParent::Device { device: 12, vaspace: 21 };
        assert_eq!(parent.handle(), 12);
        check_physical_channel(parent, 21, 0);
    }

    #[test]
    fn m1d_v570_group_channel_inherits_vaspace_and_group_from_parent() {
        check_words(&context_share(21), 12, &[(0, 21)]);
        let parent = ChannelParent::Group { group: 19, context: 20 };
        assert_eq!(parent.handle(), 19);
        check_physical_channel(parent, 0, 20);
    }

    #[test]
    fn bind_is_a_dword_and_schedule_uses_unpadded_bools() {
        assert_eq!(bind(9), [9, 0, 0, 0]);
        assert_eq!(bind(0x1234_5678), [0x78, 0x56, 0x34, 0x12]);
        assert_eq!(SCHEDULE_ENABLE, [1, 0]);
        assert_eq!(SCHEDULE_DISABLE, [0, 0]);
    }

    #[test]
    fn m1d_runlist_keeps_pri_base_and_id_distinct() {
        assert_eq!(RUNLIST_QUERY, 0x20800179);
        let mut bytes = runlist_query(9);
        check_words(&bytes, 1008, &[(0, 9)]);
        bytes[336..340].copy_from_slice(&0x0280_4000u32.to_le_bytes());
        bytes[340..344].copy_from_slice(&u32::MAX.to_le_bytes());
        bytes[672..676].copy_from_slice(&0x85u32.to_le_bytes());
        bytes[676..680].copy_from_slice(&42u32.to_le_bytes());
        assert_eq!(runlist_id(&bytes), Ok(0x85));
        assert!(runlist_id(&bytes[..1007]).is_err());
        assert!(runlist_id(&[0; 1009]).is_err());
    }

    #[test]
    fn m1d_doorbell_enables_the_runlist_and_keeps_all_vector_bits() {
        assert_eq!(work_submit_token(0xfedc, 0xfff0_a007), 0x7edc_a007);
        assert_eq!(work_submit_token(0, 0), 0x4000_0000);
        assert_eq!(work_submit_token(u32::MAX, u32::MAX), 0x7fff_ffff);
    }

    #[test]
    fn get_engines_selects_a_reported_copy_within_count() {
        let mut reply = [0; 340];
        assert!(copy_engine(&reply).is_err());
        reply[0] = 3;
        reply[4] = 0x08;
        reply[8] = 0x13;
        reply[12] = 0x1b;
        reply[16] = 0x09;
        assert!(copy_engine(&reply).is_err());
        reply[0] = 4;
        assert_eq!(copy_engine(&reply), Ok(9));
        reply[16] = 0;
        reply[336] = 0x12;
        reply[0] = 84;
        assert_eq!(copy_engine(&reply), Ok(18));
        assert!(copy_engine(&reply[..339]).is_err());
        reply[0] = 85;
        assert!(copy_engine(&reply).is_err());
    }

    #[test]
    fn falcon_context_info_promote_and_evict_match_r570_layouts() {
        assert_eq!(rm_engine_type_for_nvenc(0), Some(0x25));
        assert_eq!(rm_engine_type_for_nvenc(1), Some(0x26));
        assert_eq!(rm_engine_type_for_nvenc(2), Some(0x27));
        assert_eq!(rm_engine_type_for_nvenc(3), Some(0x28));
        assert_eq!(rm_engine_type_for_nvenc(4), None);

        assert_eq!(CONSTRUCTED_FALCON_INFO_BYTES, 1284);
        let mut table = [0u8; CONSTRUCTED_FALCON_INFO_BYTES];
        assert!(constructed_falcon_info(&table[..1283], 0x10).is_err());
        table[..4].copy_from_slice(&65u32.to_le_bytes());
        assert!(constructed_falcon_info(&table, 0x10).is_err());
        table[..4].copy_from_slice(&2u32.to_le_bytes());
        for (i, w) in [0x0100u32, 1, 0x2000, 2, 0x001c_0000].into_iter().enumerate() {
            table[4 + i * 4..8 + i * 4].copy_from_slice(&w.to_le_bytes());
        }
        for (i, w) in [0x0200u32, 3, 0x8000, 4, 0x001c_4000].into_iter().enumerate() {
            table[24 + i * 4..28 + i * 4].copy_from_slice(&w.to_le_bytes());
        }
        // Stale entry past numConstructedFalcons must be ignored.
        table[44..48].copy_from_slice(&0x0300u32.to_le_bytes());
        assert_eq!(constructed_falcon_info(&table, 0x0200), Ok(ConstructedFalconInfo {
            eng_desc: 0x0200,
            ctx_attr: 3,
            ctx_buffer_size: 0x8000,
            addr_space_list: 4,
            register_base: 0x001c_4000,
        }));
        assert!(constructed_falcon_info(&table, 0x0300).is_err());

        check_words(&promote_ctx(0x1b, 0xc1d0_0001, 1, 22, 0x1_0060_0000, 0x8000), 560, &[
            (0x00, 0x1b), (0x04, 0xc1d0_0001), (0x08, 1), (0x0c, 0xc1d0_0001),
            (0x10, 22), (0x18, 0x0060_0000), (0x1c, 1), (0x20, 0x8000),
        ]);
        check_words(&evict_ctx(0x1b, 0xc1d0_0001, 1, 22), 20, &[
            (0x00, 0x1b), (0x04, 0xc1d0_0001), (0x08, 1), (0x0c, 0xc1d0_0001), (0x10, 22),
        ]);
    }

    #[test]
    fn gr_ctxbuf_info_and_multi_entry_promote_ctx_match_r570_layouts() {
        assert_eq!(GR_CTXBUF_INFO_BYTES, 1664);
        let mut reply = [0u8; GR_CTXBUF_INFO_BYTES];
        let set_entry = |buf: &mut [u8], idx: usize, size: u32, align: u32| {
            buf[idx * 8..idx * 8 + 4].copy_from_slice(&size.to_le_bytes());
            buf[idx * 8 + 4..idx * 8 + 8].copy_from_slice(&align.to_le_bytes());
        };
        set_entry(&mut reply, 0x00, 0x10_0100, 0x1000);   // MAIN -> +0x40000
        set_entry(&mut reply, 0x10, 0x2000, 0x1000);      // PATCH
        set_entry(&mut reply, 0x13, 0x0060_0000, 0x1000); // ATTRIBUTE_CB -> next_pow2 = 8 MiB
        set_entry(&mut reply, 0x18, 0x1_0000, 0x1000);    // PRIV_ACCESS_MAP + synthesized 11
        let specs = parse_gr_ctxbuf_info(&reply).unwrap();
        assert_eq!(specs.len(), 5);
        assert_eq!((specs[0].buffer_id, specs[0].alloc_size, specs[0].va_align), (0, 0x14_1000, 0x1_0000));
        assert_eq!((specs[1].buffer_id, specs[1].alloc_size, specs[1].va_align), (2, 0x2000, 0x1000));
        assert_eq!((specs[2].buffer_id, specs[2].alloc_size, specs[2].va_align), (5, 0x60_0000, 0x80_0000));
        assert_eq!((specs[3].buffer_id, specs[3].ro, specs[3].golden_only), (10, true, false));
        assert_eq!((specs[4].buffer_id, specs[4].ro, specs[4].golden_only), (11, true, true));

        let entries = [
            PromoteCtxEntry {
                gpu_phys_addr: 0x0400_0000, gpu_virt_addr: 0x0100_0000, size: 0x14_1000,
                phys_attr: PROMOTE_CTX_PHYS_ATTR_CONTIG_VRAM, buffer_id: 0, initialize: true, nonmapped: false,
            },
            PromoteCtxEntry {
                gpu_phys_addr: 0x0420_0000, gpu_virt_addr: 0, size: 0x1_0000,
                phys_attr: PROMOTE_CTX_PHYS_ATTR_CONTIG_VRAM, buffer_id: 10, initialize: true, nonmapped: true,
            },
        ];
        let wire = promote_ctx_entries(1, 0xc1d0_0001, 1, 30, &entries).unwrap();
        check_words(&wire, 560, &[
            (0x00, 1), (0x04, 0xc1d0_0001), (0x08, 1), (0x0c, 0xc1d0_0001), (0x10, 30), (0x28, 2),
            (0x30, 0x0400_0000), (0x38, 0x0100_0000), (0x40, 0x14_1000), (0x48, 4), (0x4c, 0x0001_0000),
            (0x50, 0x0420_0000), (0x60, 0x1_0000), (0x68, 4), (0x6c, 0x0101_000a),
        ]);
    }
}
