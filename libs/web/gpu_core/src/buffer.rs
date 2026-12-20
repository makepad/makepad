#![forbid(unsafe_code)]

//! Buffer metadata, mandatory zero-initialization tracking, O(N/256) chunked index-buffer
//! max-vertex validation (`CHUNK_INDICES = 256`), `u8 -> u16` index widening, and pre-draw
//! vertex/instance bounds checking.

use std::collections::HashMap;

use makepad_hal::types::{buffer_kind, Id as HalId};
use makepad_web_types::{
    GpuBufferId, GpuBufferUsage, GpuError, GpuIndexFormat, GpuVertexBufferLayout,
    GpuVertexStepMode,
};

/// Chunk granularity for cached maximum vertex indices (`60K indices -> ~235 cached u32s`).
pub const CHUNK_INDICES: usize = 256;

/// Sentinel value meaning a chunk contained only primitive-restart sentinels (no real vertex).
const EMPTY_MAX: u32 = u32::MAX;

#[derive(Clone, Debug, Default)]
struct ChunkTable {
    maxima: Vec<u32>,
    dirty: Vec<bool>,
}

impl ChunkTable {
    fn new(element_count: usize) -> Self {
        let chunks = element_count.div_ceil(CHUNK_INDICES);
        Self {
            maxima: vec![0; chunks],
            dirty: vec![false; chunks],
        }
    }

    fn invalidate_elements(&mut self, first_elem: usize, elem_count: usize) {
        if elem_count == 0 || self.dirty.is_empty() {
            return;
        }
        let c_start = (first_elem / CHUNK_INDICES).min(self.dirty.len() - 1);
        let last_elem = first_elem.saturating_add(elem_count - 1);
        let c_end = (last_elem / CHUNK_INDICES).min(self.dirty.len() - 1);
        for d in &mut self.dirty[c_start..=c_end] {
            *d = true;
        }
    }
}

/// Chunked max-vertex cache over an `INDEX` buffer's CPU shadow.
#[derive(Clone, Debug)]
pub struct IndexChunkCache {
    u16_plain: ChunkTable,
    u16_restart: ChunkTable,
    u32_plain: ChunkTable,
    u32_restart: ChunkTable,
    pub recomputed_chunks: u64,
}

impl IndexChunkCache {
    pub fn new(byte_len: usize) -> Self {
        let u16_elems = byte_len / 2;
        let u32_elems = byte_len / 4;
        Self {
            u16_plain: ChunkTable::new(u16_elems),
            u16_restart: ChunkTable::new(u16_elems),
            u32_plain: ChunkTable::new(u32_elems),
            u32_restart: ChunkTable::new(u32_elems),
            recomputed_chunks: 0,
        }
    }

    /// Marks only the chunks overlapping `[byte_offset, byte_offset + byte_len)` dirty.
    pub fn invalidate_byte_range(&mut self, byte_offset: usize, byte_len: usize) {
        if byte_len == 0 {
            return;
        }
        let byte_end = byte_offset.saturating_add(byte_len);
        let u16_start = byte_offset / 2;
        let u16_end = byte_end.div_ceil(2);
        let u16_cnt = u16_end.saturating_sub(u16_start);
        self.u16_plain.invalidate_elements(u16_start, u16_cnt);
        self.u16_restart.invalidate_elements(u16_start, u16_cnt);

        let u32_start = byte_offset / 4;
        let u32_end = byte_end.div_ceil(4);
        let u32_cnt = u32_end.saturating_sub(u32_start);
        self.u32_plain.invalidate_elements(u32_start, u32_cnt);
        self.u32_restart.invalidate_elements(u32_start, u32_cnt);
    }

    pub fn dirty_chunk_count(&self, format: GpuIndexFormat, ignore_restart: bool) -> usize {
        let t = match (format, ignore_restart) {
            (GpuIndexFormat::Uint16, false) => &self.u16_plain,
            (GpuIndexFormat::Uint16, true) => &self.u16_restart,
            (GpuIndexFormat::Uint32, false) => &self.u32_plain,
            (GpuIndexFormat::Uint32, true) => &self.u32_restart,
        };
        t.dirty.iter().filter(|&&d| d).count()
    }

    /// Computes the maximum vertex index in `[first_index, first_index + index_count)` starting
    /// at `byte_offset` in `shadow`. Returns `Ok(None)` when `index_count == 0` or every index is
    /// a primitive-restart sentinel.
    pub fn max_index_in_range(
        &mut self,
        shadow: &[u8],
        byte_offset: u64,
        first_index: u32,
        index_count: u32,
        format: GpuIndexFormat,
        ignore_restart: bool,
    ) -> Result<Option<u32>, GpuError> {
        let elem_size: usize = match format {
            GpuIndexFormat::Uint16 => 2,
            GpuIndexFormat::Uint32 => 4,
        };
        let byte_off = usize::try_from(byte_offset)
            .map_err(|_| GpuError::Validation("index buffer offset overflow".into()))?;
        let first = first_index as usize;
        let count = index_count as usize;
        let start_bytes = byte_off
            .checked_add(first.checked_mul(elem_size).ok_or_else(|| {
                GpuError::Validation("index range byte offset overflow".into())
            })?)
            .ok_or_else(|| GpuError::Validation("index range byte offset overflow".into()))?;
        let total_bytes = count
            .checked_mul(elem_size)
            .ok_or_else(|| GpuError::Validation("index range byte size overflow".into()))?;
        let end_bytes = start_bytes
            .checked_add(total_bytes)
            .ok_or_else(|| GpuError::Validation("index range end overflow".into()))?;
        if end_bytes > shadow.len() {
            return Err(GpuError::Validation(format!(
                "index range [{start_bytes}..{end_bytes}) exceeds index buffer size {}",
                shadow.len()
            )));
        }
        if count == 0 {
            return Ok(None);
        }

        // Unaligned byte_offset fallback: scan range directly (rare, still bounded).
        if byte_off % elem_size != 0 {
            return Ok(scan_slice_max(
                &shadow[start_bytes..end_bytes],
                format,
                ignore_restart,
            ));
        }

        let elem_start = start_bytes / elem_size;
        let elem_end = elem_start + count;
        let total_elems = shadow.len() / elem_size;
        let (table, recomputed) = match (format, ignore_restart) {
            (GpuIndexFormat::Uint16, false) => (&mut self.u16_plain, &mut self.recomputed_chunks),
            (GpuIndexFormat::Uint16, true) => (&mut self.u16_restart, &mut self.recomputed_chunks),
            (GpuIndexFormat::Uint32, false) => (&mut self.u32_plain, &mut self.recomputed_chunks),
            (GpuIndexFormat::Uint32, true) => (&mut self.u32_restart, &mut self.recomputed_chunks),
        };

        let mut best: Option<u32> = None;
        let merge = |best: &mut Option<u32>, cand: Option<u32>| {
            if let Some(v) = cand {
                *best = Some(best.map_or(v, |cur| cur.max(v)));
            }
        };

        let first_chunk = elem_start / CHUNK_INDICES;
        let last_chunk = (elem_end - 1) / CHUNK_INDICES;
        if first_chunk == last_chunk {
            return Ok(scan_slice_max(
                &shadow[elem_start * elem_size..elem_end * elem_size],
                format,
                ignore_restart,
            ));
        }

        // Partial head
        let head_end = (first_chunk + 1) * CHUNK_INDICES;
        if elem_start % CHUNK_INDICES != 0 {
            merge(
                &mut best,
                scan_slice_max(
                    &shadow[elem_start * elem_size..head_end * elem_size],
                    format,
                    ignore_restart,
                ),
            );
        }

        // Interior whole chunks (including first_chunk if aligned, and last_chunk if full)
        let interior_start = if elem_start % CHUNK_INDICES == 0 {
            first_chunk
        } else {
            first_chunk + 1
        };
        let last_chunk_end = ((last_chunk + 1) * CHUNK_INDICES).min(total_elems);
        let interior_end = if elem_end == last_chunk_end {
            last_chunk + 1
        } else {
            last_chunk
        };

        for c in interior_start..interior_end {
            if table.dirty[c] {
                let cs = c * CHUNK_INDICES;
                let ce = ((c + 1) * CHUNK_INDICES).min(total_elems);
                let m = scan_slice_max(&shadow[cs * elem_size..ce * elem_size], format, ignore_restart);
                table.maxima[c] = m.unwrap_or(EMPTY_MAX);
                table.dirty[c] = false;
                *recomputed += 1;
            }
            let cached = table.maxima[c];
            if cached != EMPTY_MAX {
                merge(&mut best, Some(cached));
            }
        }

        // Partial tail
        if elem_end < last_chunk_end {
            let tail_start = last_chunk * CHUNK_INDICES;
            merge(
                &mut best,
                scan_slice_max(
                    &shadow[tail_start * elem_size..elem_end * elem_size],
                    format,
                    ignore_restart,
                ),
            );
        }

        Ok(best)
    }
}

fn scan_slice_max(bytes: &[u8], format: GpuIndexFormat, ignore_restart: bool) -> Option<u32> {
    let mut best: Option<u32> = None;
    match format {
        GpuIndexFormat::Uint16 => {
            for chunk in bytes.chunks_exact(2) {
                let v = u16::from_le_bytes([chunk[0], chunk[1]]);
                if ignore_restart && v == u16::MAX {
                    continue;
                }
                let vu = v as u32;
                best = Some(best.map_or(vu, |cur| cur.max(vu)));
            }
        }
        GpuIndexFormat::Uint32 => {
            for chunk in bytes.chunks_exact(4) {
                let v = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if ignore_restart && v == u32::MAX {
                    continue;
                }
                best = Some(best.map_or(v, |cur| cur.max(v)));
            }
        }
    }
    best
}

/// Widens WebGL1 `UNSIGNED_BYTE` (`u8`) indices into little-endian `u16` bytes suitable for
/// HAL index buffers.
pub fn widen_u8_indices_to_u16(u8_indices: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(u8_indices.len() * 2);
    for &idx in u8_indices {
        out.extend_from_slice(&(idx as u16).to_le_bytes());
    }
    out
}

/// Maps Web3D `GpuBufferUsage` flags into HAL `buffer_kind::*` bitmask.
pub fn map_buffer_kind(usage: GpuBufferUsage) -> u16 {
    let mut kind = if usage.contains(GpuBufferUsage::STORAGE) {
        buffer_kind::STORAGE
    } else if usage.contains(GpuBufferUsage::INDEX) {
        buffer_kind::INDEX
    } else if usage.contains(GpuBufferUsage::UNIFORM) {
        buffer_kind::UNIFORM
    } else if usage.contains(GpuBufferUsage::VERTEX) {
        buffer_kind::VERTEX
    } else {
        buffer_kind::STORAGE
    };
    if usage.contains(GpuBufferUsage::INDIRECT) {
        kind |= buffer_kind::INDIRECT;
    }
    if usage.contains(GpuBufferUsage::MAP_READ) || usage.contains(GpuBufferUsage::COPY_SRC) {
        kind |= buffer_kind::READBACK;
    }
    kind
}

/// Whether this buffer retains a zero-initialized CPU shadow for O(1) index validation,
/// VAO repacking, indirect validation, or fast non-storage reads.
pub fn needs_cpu_shadow(usage: GpuBufferUsage) -> bool {
    let gpu_written = usage.contains(GpuBufferUsage::STORAGE) || usage.contains(GpuBufferUsage::QUERY_RESOLVE);
    usage.contains(GpuBufferUsage::INDEX)
        || usage.contains(GpuBufferUsage::VERTEX)
        || usage.contains(GpuBufferUsage::UNIFORM)
        || usage.contains(GpuBufferUsage::INDIRECT)
        || (!gpu_written && (usage.contains(GpuBufferUsage::MAP_READ) || usage.contains(GpuBufferUsage::COPY_SRC)))
}

/// Live buffer state tracked per `HalGpuDevice`.
pub struct BufferEntry {
    pub hal_id: HalId,
    pub size: u64,
    pub usage: GpuBufferUsage,
    pub generation: u64,
    pub zero_initialized: bool,
    pub cpu_shadow: Option<Vec<u8>>,
    /// Whether `cpu_shadow` holds the buffer's contents. A GPU-side copy from a buffer without
    /// a current shadow stales it, until a CPU write or clear of the whole buffer.
    pub shadow_valid: bool,
    pub index_cache: Option<IndexChunkCache>,
    pub widened_u16_hal: Option<(HalId, u64)>,
    /// HAL view buffers of bound sub-ranges, keyed `(offset, size, buffer kind)`, with the
    /// generation their contents were copied at (see `bind_state::buffer_view`).
    pub views: HashMap<(u64, u64, u16), (HalId, u64)>,
    /// Bytes of `views`, charged to the origin's VRAM quota.
    pub view_bytes: u64,
}

impl BufferEntry {
    pub fn new(hal_id: HalId, size: u64, usage: GpuBufferUsage) -> Result<Self, GpuError> {
        let shadow = if needs_cpu_shadow(usage) {
            let len = usize::try_from(size)
                .map_err(|_| GpuError::OutOfMemory("buffer size exceeds address space".into()))?;
            let mut v = Vec::new();
            v.try_reserve_exact(len)
                .map_err(|_| GpuError::OutOfMemory("host shadow allocation failed".into()))?;
            v.resize(len, 0u8);
            Some(v)
        } else {
            None
        };
        let index_cache = if usage.contains(GpuBufferUsage::INDEX) {
            Some(IndexChunkCache::new(shadow.as_ref().map_or(0, Vec::len)))
        } else {
            None
        };
        Ok(Self {
            hal_id,
            size,
            usage,
            generation: 1,
            zero_initialized: true,
            cpu_shadow: shadow,
            shadow_valid: true,
            index_cache,
            widened_u16_hal: None,
            views: HashMap::new(),
            view_bytes: 0,
        })
    }

    pub fn write_shadow(&mut self, offset: u64, data: &[u8]) {
        if let Some(shadow) = &mut self.cpu_shadow {
            let off = offset as usize;
            shadow[off..off + data.len()].copy_from_slice(data);
            if let Some(cache) = &mut self.index_cache {
                cache.invalidate_byte_range(off, data.len());
            }
        }
        self.shadow_valid |= offset == 0 && data.len() as u64 == self.size;
        self.generation += 1;
    }

    pub fn clear_shadow(&mut self, offset: u64, len: u64) {
        if let Some(shadow) = &mut self.cpu_shadow {
            let off = offset as usize;
            let n = len as usize;
            shadow[off..off + n].fill(0);
            if let Some(cache) = &mut self.index_cache {
                cache.invalidate_byte_range(off, n);
            }
        }
        self.shadow_valid |= offset == 0 && len == self.size;
        self.generation += 1;
    }

    /// A GPU write (a writable storage binding): the shadow no longer holds the contents.
    pub fn mark_gpu_written(&mut self) {
        self.shadow_valid = false;
        self.generation += 1;
    }

    /// Whether a CPU consumer of the shadow (vertex repacking, index validation) must first
    /// read the buffer back.
    pub fn shadow_stale(&self) -> bool {
        self.cpu_shadow.is_some() && !self.shadow_valid
    }

    /// Replaces the shadow with the buffer's contents read back from the GPU.
    pub fn refresh_shadow(&mut self, bytes: &[u8]) {
        if let Some(shadow) = &mut self.cpu_shadow {
            let n = shadow.len().min(bytes.len());
            shadow[..n].copy_from_slice(&bytes[..n]);
            if let Some(cache) = &mut self.index_cache {
                cache.invalidate_byte_range(0, shadow.len());
            }
            self.shadow_valid = n == shadow.len();
        }
    }
}

/// Active vertex buffer binding recorded inside a render pass.
#[derive(Clone, Copy, Debug)]
pub struct BoundVertexBuffer {
    pub buffer: GpuBufferId,
    pub offset: u64,
    pub size: u64,
}

/// Validates all vertex and instanced attribute buffer bounds for a non-indexed draw.
pub fn validate_draw_bounds(
    layouts: &[GpuVertexBufferLayout],
    bound_vbs: &HashMap<u32, BoundVertexBuffer>,
    buffers: &HashMap<GpuBufferId, BufferEntry>,
    vertex_count: u32,
    first_vertex: u32,
    instance_count: u32,
    first_instance: u32,
    constant_attribs: &HashMap<u32, [f32; 4]>,
) -> Result<(), GpuError> {
    if vertex_count == 0 || instance_count == 0 {
        return Ok(());
    }
    let max_vertex = (first_vertex as u64)
        .checked_add(vertex_count as u64 - 1)
        .ok_or_else(|| GpuError::Validation("vertex range overflow".into()))?;
    validate_vertex_and_instance_bounds(
        layouts,
        bound_vbs,
        buffers,
        max_vertex,
        first_instance,
        instance_count,
        constant_attribs,
    )
}

/// Validates index range, computes max referenced vertex via `IndexChunkCache`, applies
/// `base_vertex`, and checks all vertex and instanced attribute bounds.
/// Returns `Ok(Some(max_vertex))` (or `Ok(None)` if empty/all-restart).
#[allow(clippy::too_many_arguments)]
pub fn validate_draw_indexed_bounds(
    layouts: &[GpuVertexBufferLayout],
    bound_vbs: &HashMap<u32, BoundVertexBuffer>,
    buffers: &mut HashMap<GpuBufferId, BufferEntry>,
    index_buffer: GpuBufferId,
    index_format: GpuIndexFormat,
    index_offset: u64,
    index_bound_size: u64,
    first_index: u32,
    index_count: u32,
    base_vertex: i32,
    instance_count: u32,
    first_instance: u32,
    strip_restart: bool,
    constant_attribs: &HashMap<u32, [f32; 4]>,
) -> Result<Option<u32>, GpuError> {
    if index_count == 0 || instance_count == 0 {
        return Ok(None);
    }
    let elem_size: u64 = match index_format {
        GpuIndexFormat::Uint16 => 2,
        GpuIndexFormat::Uint32 => 4,
    };
    let req_bytes = (first_index as u64)
        .checked_add(index_count as u64)
        .and_then(|n| n.checked_mul(elem_size))
        .ok_or_else(|| GpuError::Validation("index range overflow".into()))?;
    if req_bytes > index_bound_size {
        return Err(GpuError::Validation(format!(
            "index draw range ({req_bytes} bytes) exceeds bound index slice ({index_bound_size} bytes)"
        )));
    }

    let max_raw = {
        let entry = buffers
            .get_mut(&index_buffer)
            .ok_or_else(|| GpuError::Validation("unknown index buffer".into()))?;
        if !entry.usage.contains(GpuBufferUsage::INDEX) {
            return Err(GpuError::Validation(
                "buffer bound as index buffer lacks INDEX usage".into(),
            ));
        }
        let shadow = entry
            .cpu_shadow
            .as_deref()
            .ok_or_else(|| GpuError::Validation("index buffer missing CPU shadow".into()))?;
        let cache = entry
            .index_cache
            .as_mut()
            .ok_or_else(|| GpuError::Validation("index buffer missing chunk cache".into()))?;
        cache.max_index_in_range(
            shadow,
            index_offset,
            first_index,
            index_count,
            index_format,
            strip_restart,
        )?
    };

    let Some(max_raw) = max_raw else {
        return Ok(None);
    };
    let signed_max = (max_raw as i64)
        .checked_add(base_vertex as i64)
        .ok_or_else(|| GpuError::Validation("base_vertex addition overflow".into()))?;
    if signed_max < 0 {
        return Err(GpuError::Validation(format!(
            "indexed draw produced negative vertex index {signed_max}"
        )));
    }
    if base_vertex < 0 {
        // Also verify minimum vertex index cannot go negative if base_vertex < 0.
        let entry = buffers.get(&index_buffer).unwrap();
        let shadow = entry.cpu_shadow.as_deref().unwrap();
        let start = (index_offset + first_index as u64 * elem_size) as usize;
        let end = start + (index_count as u64 * elem_size) as usize;
        if let Some(min_raw) = scan_slice_min(&shadow[start..end], index_format, strip_restart) {
            if (min_raw as i64) + (base_vertex as i64) < 0 {
                return Err(GpuError::Validation(
                    "indexed draw with negative base_vertex underflows vertex 0".into(),
                ));
            }
        }
    }
    let max_vertex = signed_max as u64;
    validate_vertex_and_instance_bounds(
        layouts,
        bound_vbs,
        buffers,
        max_vertex,
        first_instance,
        instance_count,
        constant_attribs,
    )?;
    u32::try_from(max_vertex)
        .map(Some)
        .map_err(|_| GpuError::Validation("max vertex index exceeds u32".into()))
}

fn scan_slice_min(bytes: &[u8], format: GpuIndexFormat, ignore_restart: bool) -> Option<u32> {
    let mut best: Option<u32> = None;
    match format {
        GpuIndexFormat::Uint16 => {
            for chunk in bytes.chunks_exact(2) {
                let v = u16::from_le_bytes([chunk[0], chunk[1]]);
                if ignore_restart && v == u16::MAX {
                    continue;
                }
                let vu = v as u32;
                best = Some(best.map_or(vu, |cur| cur.min(vu)));
            }
        }
        GpuIndexFormat::Uint32 => {
            for chunk in bytes.chunks_exact(4) {
                let v = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if ignore_restart && v == u32::MAX {
                    continue;
                }
                best = Some(best.map_or(v, |cur| cur.min(v)));
            }
        }
    }
    best
}

fn validate_vertex_and_instance_bounds(
    layouts: &[GpuVertexBufferLayout],
    bound_vbs: &HashMap<u32, BoundVertexBuffer>,
    buffers: &HashMap<GpuBufferId, BufferEntry>,
    max_vertex: u64,
    first_instance: u32,
    instance_count: u32,
    constant_attribs: &HashMap<u32, [f32; 4]>,
) -> Result<(), GpuError> {
    for (slot_idx, layout) in layouts.iter().enumerate() {
        if layout.attributes.is_empty() {
            continue;
        }
        let Some(binding) = bound_vbs.get(&(slot_idx as u32)) else {
            let all_const = layout
                .attributes
                .iter()
                .all(|a| constant_attribs.contains_key(&a.shader_location));
            if all_const {
                continue;
            }
            return Err(GpuError::Validation(format!(
                "vertex buffer slot {slot_idx} is not bound"
            )));
        };
        let buf = buffers
            .get(&binding.buffer)
            .ok_or_else(|| GpuError::Validation(format!("unknown vertex buffer in slot {slot_idx}")))?;
        if !buf.usage.contains(GpuBufferUsage::VERTEX) {
            return Err(GpuError::Validation(format!(
                "buffer bound to vertex slot {slot_idx} lacks VERTEX usage"
            )));
        }
        let max_slice_end = binding
            .offset
            .checked_add(binding.size)
            .ok_or_else(|| GpuError::Validation("vertex buffer slice overflow".into()))?;
        if max_slice_end > buf.size {
            return Err(GpuError::Validation(format!(
                "vertex buffer slot {slot_idx} bound range exceeds buffer size"
            )));
        }
        let max_elem = match layout.step_mode {
            GpuVertexStepMode::Vertex => max_vertex,
            GpuVertexStepMode::Instance { divisor } => {
                if divisor == 0 {
                    0
                } else {
                    let last_inst = (first_instance as u64)
                        .checked_add(instance_count as u64 - 1)
                        .ok_or_else(|| GpuError::Validation("instance range overflow".into()))?;
                    last_inst / (divisor as u64)
                }
            }
        };
        for attr in &layout.attributes {
            let fmt_bytes = attr.format.byte_size() as u64;
            let required = attr
                .offset
                .checked_add(
                    max_elem
                        .checked_mul(layout.array_stride)
                        .ok_or_else(|| GpuError::Validation("vertex stride overflow".into()))?,
                )
                .and_then(|n| n.checked_add(fmt_bytes))
                .ok_or_else(|| GpuError::Validation("vertex attribute offset overflow".into()))?;
            if required > binding.size {
                return Err(GpuError::Validation(format!(
                    "OOB vertex attribute at location {} (slot {}): requires {} bytes (max_elem={}, stride={}, offset={}, fmt={}), bound size is {}",
                    attr.shader_location, slot_idx, required, max_elem, layout.array_stride, attr.offset, fmt_bytes, binding.size
                )));
            }
        }
    }
    Ok(())
}

/// Self-contained zero-initialized CPU buffer store for `HalBackendMode::Headless` sessions,
/// keeping explicit headless sessions decoupled from the single process-wide `Hal::global()`.
#[derive(Default)]
pub(crate) struct HeadlessBufferStore {
    buffers: HashMap<HalId, Vec<u8>>,
}

impl HeadlessBufferStore {
    pub(crate) fn create(&mut self, id: HalId, size: u64) {
        let Ok(len) = usize::try_from(size.max(4)) else { return };
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(len).is_ok() {
            bytes.resize(len, 0);
            self.buffers.insert(id, bytes);
        }
    }

    pub(crate) fn update(&mut self, id: HalId, offset: u64, data: &[u8]) {
        let (Ok(off), Some(buf)) = (usize::try_from(offset), self.buffers.get_mut(&id)) else { return };
        if let Some(dst) = off.checked_add(data.len()).and_then(|end| buf.get_mut(off..end)) {
            dst.copy_from_slice(data);
        }
    }

    pub(crate) fn clear(&mut self, id: HalId, offset: u64, len: u64) {
        let (Ok(off), Ok(n), Some(buf)) = (usize::try_from(offset), usize::try_from(len), self.buffers.get_mut(&id)) else { return };
        if let Some(dst) = off.checked_add(n).and_then(|end| buf.get_mut(off..end)) {
            dst.fill(0);
        }
    }

    pub(crate) fn copy(&mut self, src: HalId, dst: HalId, src_off: u64, dst_off: u64, len: u64) {
        let (Ok(so), Ok(doff), Ok(n)) = (usize::try_from(src_off), usize::try_from(dst_off), usize::try_from(len)) else { return };
        let Some(data) = self
            .buffers
            .get(&src)
            .and_then(|b| so.checked_add(n).and_then(|end| b.get(so..end)))
            .map(|sl| sl.to_vec())
        else {
            return;
        };
        if let Some(target) = self.buffers.get_mut(&dst) {
            if let Some(slice) = doff.checked_add(n).and_then(|end| target.get_mut(doff..end)) {
                slice.copy_from_slice(&data);
            }
        }
    }

    pub(crate) fn destroy(&mut self, id: HalId) {
        self.buffers.remove(&id);
    }

    pub(crate) fn read(&self, id: HalId, offset: u64, len: u64) -> Result<Vec<u8>, GpuError> {
        let (Ok(off), Ok(n)) = (usize::try_from(offset), usize::try_from(len)) else {
            return Err(GpuError::Validation("headless buffer readback range overflow".into()));
        };
        let Some(slice) = self
            .buffers
            .get(&id)
            .and_then(|b| off.checked_add(n).and_then(|end| b.get(off..end)))
        else {
            return Err(GpuError::Validation("buffer readback failed (headless)".into()));
        };
        Ok(slice.to_vec())
    }
}
