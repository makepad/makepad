#![forbid(unsafe_code)]

//! Generation-cached VAO / vertex attribute repacker (`VaoRepackCache`).
//!
//! Unpacks multi-VBO, arbitrary-format (including IEEE float16, snorm/unorm 8/16,
//! 10-10-10-2, signed/unsigned int), arbitrary-stride, instanced (`divisor > 0`), and
//! disabled constant vertex attributes into tightly packed 32-bit word streams for
//! `makepad-hal` vertex (`vb`) and instance (`inst`) buffers.

use std::collections::HashMap;

use makepad_hal::types::Id as HalId;
use makepad_shader::shader_ir::IrScalar;
use makepad_web_types::{
    GpuBufferId, GpuError, GpuVertexBufferLayout, GpuVertexFormat, GpuVertexStepMode,
};

use crate::buffer::{BoundVertexBuffer, BufferEntry};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepackAttribKey {
    pub shader_location: u32,
    pub buffer_id: u64,
    pub buffer_gen: u64,
    pub byte_offset: u64,
    pub byte_stride: u64,
    pub format: GpuVertexFormat,
    pub step_mode: GpuVertexStepMode,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct VaoRepackKey {
    pub pipeline_sig: u64,
    pub float_inputs: u32,
    pub attribs: Vec<RepackAttribKey>,
    pub vertex_start: u32,
    pub vertex_count: u32,
    pub instance_start: u32,
    pub instance_count: u32,
    pub constants: Vec<(u32, [u32; 4])>,
}

/// Pure unpacked CPU word streams produced by repacking a draw's vertex & instance attributes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepackOutput {
    pub vertex_words: Vec<u32>,
    pub vertex_stride_words: u32,
    pub instance_words: Vec<u32>,
    pub instance_stride_words: u32,
}

impl RepackOutput {
    pub fn vertex_bytes(&self) -> Vec<u8> {
        words_to_le_bytes(&self.vertex_words)
    }

    pub fn instance_bytes(&self) -> Vec<u8> {
        words_to_le_bytes(&self.instance_words)
    }
}

#[derive(Clone, Debug)]
pub struct CachedRepackEntry {
    pub output: RepackOutput,
    pub vb_hal_id: Option<HalId>,
    pub inst_hal_id: Option<HalId>,
    last_used: u64,
}

/// Generation-keyed cache avoiding redundant CPU repacking on static geometry (e.g. Three.js meshes).
#[derive(Default)]
pub struct VaoRepackCache {
    entries: HashMap<VaoRepackKey, CachedRepackEntry>,
    // Reuse the attribute and constant vectors across draw lookups.
    lookup: VaoRepackKey,
    seq: u64,
    /// The first `seq` of the pass being prepared: entries used since back its recorded draws.
    pass_start: u64,
    pub hits: u64,
    pub misses: u64,
}

impl VaoRepackCache {
    /// Entries kept across passes; one pass that draws more grows the cache until it is submitted.
    pub const CAPACITY: usize = 256;

    pub fn new() -> Self {
        Self::default()
    }

    /// Starts preparing a pass. Its draws record the HAL buffers of the entries they use, so
    /// those entries are not evicted (and their buffers not destroyed) until the next pass.
    pub fn begin_pass(&mut self) {
        self.pass_start = self.seq + 1;
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up or repacks vertex & instance streams for a draw.
    /// Returns `(entry_ref, evicted_hal_buffers)` where `evicted_hal_buffers` should be destroyed
    /// on the HAL session if non-empty.
    #[allow(clippy::too_many_arguments)]
    pub fn get_or_repack(
        &mut self,
        pipeline_sig: u64,
        float_inputs: u32,
        layouts: &[GpuVertexBufferLayout],
        bound_vbs: &HashMap<u32, BoundVertexBuffer>,
        buffers: &HashMap<GpuBufferId, BufferEntry>,
        constant_attribs: &HashMap<u32, [f32; 4]>,
        vertex_start: u32,
        vertex_count: u32,
        instance_start: u32,
        instance_count: u32,
    ) -> Result<(&mut CachedRepackEntry, Vec<HalId>), GpuError> {
        let key = &mut self.lookup;
        key.pipeline_sig = pipeline_sig;
        key.float_inputs = float_inputs;
        key.vertex_start = vertex_start;
        key.vertex_count = vertex_count;
        key.instance_start = instance_start;
        key.instance_count = instance_count;
        fill_repack_sources(key, layouts, bound_vbs, buffers, constant_attribs)?;
        self.seq += 1;
        let now = self.seq;
        if self.entries.contains_key(key) {
            self.hits += 1;
            let entry = self.entries.get_mut(key).unwrap();
            entry.last_used = now;
            return Ok((entry, Vec::new()));
        }
        self.misses += 1;
        let output = repack_vertex_and_instance_streams(
            layouts, float_inputs,
            bound_vbs,
            buffers,
            constant_attribs,
            vertex_start,
            vertex_count,
            instance_start,
            instance_count,
        )?;
        let mut evicted = Vec::new();
        while self.entries.len() >= Self::CAPACITY {
            let pass_start = self.pass_start;
            let Some(oldest_key) = self
                .entries
                .iter()
                .filter(|(_, e)| e.last_used < pass_start)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest_key) {
                evicted.extend(old.vb_hal_id);
                evicted.extend(old.inst_hal_id);
            }
        }
        let entry = self.entries.entry(key.clone()).or_insert(CachedRepackEntry {
            output,
            vb_hal_id: None,
            inst_hal_id: None,
            last_used: now,
        });
        Ok((entry, evicted))
    }

    /// Drains all cached HAL buffer IDs (for device teardown / reset).
    pub fn drain_hal_buffers(&mut self) -> Vec<HalId> {
        let mut out = Vec::new();
        for (_, e) in self.entries.drain() {
            if let Some(id) = e.vb_hal_id {
                out.push(id);
            }
            if let Some(id) = e.inst_hal_id {
                out.push(id);
            }
        }
        out
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_repack_key(
    pipeline_sig: u64,
    layouts: &[GpuVertexBufferLayout],
    bound_vbs: &HashMap<u32, BoundVertexBuffer>,
    buffers: &HashMap<GpuBufferId, BufferEntry>,
    constant_attribs: &HashMap<u32, [f32; 4]>,
    vertex_start: u32,
    vertex_count: u32,
    instance_start: u32,
    instance_count: u32,
) -> Result<VaoRepackKey, GpuError> {
    let mut key = VaoRepackKey {
        pipeline_sig, vertex_start, vertex_count, instance_start, instance_count, ..Default::default()
    };
    fill_repack_sources(&mut key, layouts, bound_vbs, buffers, constant_attribs)?;
    Ok(key)
}

fn fill_repack_sources(
    key: &mut VaoRepackKey,
    layouts: &[GpuVertexBufferLayout],
    bound_vbs: &HashMap<u32, BoundVertexBuffer>,
    buffers: &HashMap<GpuBufferId, BufferEntry>,
    constant_attribs: &HashMap<u32, [f32; 4]>,
) -> Result<(), GpuError> {
    let VaoRepackKey { attribs, constants, .. } = key;
    attribs.clear();
    constants.clear();
    for (slot_idx, layout) in layouts.iter().enumerate() {
        let bound = bound_vbs.get(&(slot_idx as u32));
        for attr in &layout.attributes {
            if let Some(b) = bound {
                let entry = buffers
                    .get(&b.buffer)
                    .ok_or_else(|| GpuError::Validation("unknown vertex buffer".into()))?;
                attribs.push(RepackAttribKey {
                    shader_location: attr.shader_location,
                    buffer_id: b.buffer.0,
                    buffer_gen: entry.generation,
                    byte_offset: b.offset.saturating_add(attr.offset),
                    byte_stride: layout.array_stride,
                    format: attr.format,
                    step_mode: layout.step_mode,
                });
            } else {
                // Buffer-backed attributes never read the pass's constant at this location.
                if let Some(value) = constant_attribs.get(&attr.shader_location) {
                    constants.push((attr.shader_location, value.map(f32::to_bits)));
                }
                attribs.push(RepackAttribKey {
                    shader_location: attr.shader_location,
                    buffer_id: 0,
                    buffer_gen: 0,
                    byte_offset: attr.offset,
                    byte_stride: 0,
                    format: attr.format,
                    step_mode: layout.step_mode,
                });
            }
        }
    }
    attribs.sort_by_key(|a| a.shader_location);
    constants.sort_by_key(|(loc, _)| *loc);
    Ok(())
}

/// The unpacked component type, before any WebGL integer-to-float conversion.
pub(crate) const fn vertex_scalar(fmt: GpuVertexFormat) -> IrScalar {
    use GpuVertexFormat::*;
    match fmt {
        Uint8 | Uint8x2 | Uint8x3 | Uint8x4 | Uint16 | Uint16x2 | Uint16x3 | Uint16x4
        | Uint32 | Uint32x2 | Uint32x3 | Uint32x4 => IrScalar::U32,
        Sint8 | Sint8x2 | Sint8x3 | Sint8x4 | Sint16 | Sint16x2 | Sint16x3 | Sint16x4
        | Sint32 | Sint32x2 | Sint32x3 | Sint32x4 => IrScalar::I32,
        _ => IrScalar::F32,
    }
}

/// Number of 32-bit unpacked words emitted for a vertex attribute format.
pub const fn unpacked_word_count(fmt: GpuVertexFormat) -> u32 {
    use GpuVertexFormat::*;
    match fmt {
        Uint8 | Sint8 | Unorm8 | Snorm8 | Uint16 | Sint16 | Unorm16 | Snorm16 | Float16
        | Float32 | Uint32 | Sint32 => 1,
        Uint8x2 | Sint8x2 | Unorm8x2 | Snorm8x2 | Uint16x2 | Sint16x2 | Unorm16x2 | Snorm16x2
        | Float16x2 | Float32x2 | Uint32x2 | Sint32x2 => 2,
        Uint8x3 | Sint8x3 | Unorm8x3 | Snorm8x3 | Uint16x3 | Sint16x3 | Unorm16x3 | Snorm16x3
        | Float16x3 | Float32x3 | Uint32x3 | Sint32x3 => 3,
        Uint8x4 | Sint8x4 | Unorm8x4 | Snorm8x4 | Uint16x4 | Sint16x4 | Unorm16x4 | Snorm16x4
        | Float16x4 | Float32x4 | Uint32x4 | Sint32x4 | Unorm10_10_10_2 | Snorm10_10_10_2 | Unorm8x4Bgra => 4,
    }
}

struct AttrSource<'a> {
    cast_to_float: bool,
    location: u32,
    format: GpuVertexFormat,
    word_count: u32,
    step_mode: GpuVertexStepMode,
    bytes: Option<&'a [u8]>,
    base_offset: usize,
    stride: usize,
    constant: [f32; 4],
}

/// Pure function unpacking multi-VBO vertex & instanced attributes into contiguous 32-bit word streams.
#[allow(clippy::too_many_arguments)]
pub fn repack_vertex_and_instance_streams(
    layouts: &[GpuVertexBufferLayout],
    float_inputs: u32,
    bound_vbs: &HashMap<u32, BoundVertexBuffer>,
    buffers: &HashMap<GpuBufferId, BufferEntry>,
    constant_attribs: &HashMap<u32, [f32; 4]>,
    vertex_start: u32,
    vertex_count: u32,
    instance_start: u32,
    instance_count: u32,
) -> Result<RepackOutput, GpuError> {
    let mut vert_sources: Vec<AttrSource<'_>> = Vec::new();
    let mut inst_sources: Vec<AttrSource<'_>> = Vec::new();

    for (slot_idx, layout) in layouts.iter().enumerate() {
        let bound = bound_vbs.get(&(slot_idx as u32));
        for attr in &layout.attributes {
            let constant = constant_attribs
                .get(&attr.shader_location)
                .copied()
                .unwrap_or([0.0, 0.0, 0.0, 1.0]);
            let (bytes, base_offset) = if let Some(b) = bound {
                let entry = buffers
                    .get(&b.buffer)
                    .ok_or_else(|| GpuError::Validation("missing vertex buffer".into()))?;
                let shadow = entry.cpu_shadow.as_deref().ok_or_else(|| {
                    GpuError::Validation("vertex buffer missing CPU shadow".into())
                })?;
                let off = usize::try_from(b.offset.saturating_add(attr.offset))
                    .map_err(|_| GpuError::Validation("vertex attribute offset overflow".into()))?;
                (Some(shadow), off)
            } else {
                (None, 0)
            };
            let src = AttrSource {
                cast_to_float: (1u32.checked_shl(attr.shader_location).unwrap_or(0) & float_inputs) != 0,
                location: attr.shader_location,
                format: attr.format,
                word_count: unpacked_word_count(attr.format),
                step_mode: layout.step_mode,
                bytes,
                base_offset,
                stride: layout.array_stride as usize,
                constant,
            };
            match layout.step_mode {
                GpuVertexStepMode::Vertex => vert_sources.push(src),
                GpuVertexStepMode::Instance { .. } => inst_sources.push(src),
            }
        }
    }
    vert_sources.sort_by_key(|a| a.location);
    inst_sources.sort_by_key(|a| a.location);

    let vertex_stride_words: u32 = vert_sources.iter().map(|a| a.word_count).sum();
    let instance_stride_words: u32 = inst_sources.iter().map(|a| a.word_count).sum();

    let mut vertex_words = Vec::with_capacity(vertex_count as usize * vertex_stride_words as usize);
    if vertex_stride_words > 0 && vertex_count > 0 {
        for v in 0..vertex_count {
            let elem = (vertex_start as usize) + (v as usize);
            for src in &vert_sources {
                emit_attr_words(src, elem, &mut vertex_words)?;
            }
        }
    }

    let mut instance_words =
        Vec::with_capacity(instance_count as usize * instance_stride_words as usize);
    if instance_stride_words > 0 && instance_count > 0 {
        for i in 0..instance_count {
            let inst_id = (instance_start as usize) + (i as usize);
            for src in &inst_sources {
                let divisor = match src.step_mode {
                    GpuVertexStepMode::Instance { divisor } => divisor,
                    GpuVertexStepMode::Vertex => 1,
                };
                let elem = if divisor == 0 {
                    0
                } else {
                    inst_id / (divisor as usize)
                };
                emit_attr_words(src, elem, &mut instance_words)?;
            }
        }
    }

    Ok(RepackOutput {
        vertex_words,
        vertex_stride_words,
        instance_words,
        instance_stride_words,
    })
}

fn emit_attr_words(src: &AttrSource<'_>, elem: usize, out: &mut Vec<u32>) -> Result<(), GpuError> {
    let Some(bytes) = src.bytes else {
        for c in 0..src.word_count as usize {
            out.push(src.constant[c].to_bits());
        }
        return Ok(());
    };
    let size = src.format.byte_size() as usize;
    let start = src
        .base_offset
        .checked_add(elem.checked_mul(src.stride).ok_or_else(|| {
            GpuError::Validation("vertex repack offset overflow".into())
        })?)
        .ok_or_else(|| GpuError::Validation("vertex repack offset overflow".into()))?;
    let end = start
        .checked_add(size)
        .ok_or_else(|| GpuError::Validation("vertex repack end overflow".into()))?;
    let slice = bytes
        .get(start..end)
        .ok_or_else(|| GpuError::Validation("vertex repack OOB slice".into()))?;
    let first = out.len();
    unpack_format_to_words(src.format, slice, out);
    if src.cast_to_float {
        match vertex_scalar(src.format) {
            IrScalar::U32 => {
                for v in &mut out[first..] { *v = (*v as f32).to_bits(); }
            }
            IrScalar::I32 => {
                for v in &mut out[first..] { *v = (*v as i32 as f32).to_bits(); }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Decodes IEEE-754 binary16 (`u16`) to `f32` in pure safe Rust.
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits as u32) & 0x8000) << 16;
    let exp = ((bits as u32) >> 10) & 0x1f;
    let mant = (bits as u32) & 0x03ff;
    let f32_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e = 127 - 14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | 0x7f80_0000 | (mant << 13)
    } else {
        sign | ((exp + (127 - 15)) << 23) | (mant << 13)
    };
    f32::from_bits(f32_bits)
}

/// Unpacks one vertex attribute element into 1..=4 32-bit words (`f32::to_bits`, `u32`, or `i32 as u32`).
pub fn unpack_format_to_words(fmt: GpuVertexFormat, b: &[u8], out: &mut Vec<u32>) {
    use GpuVertexFormat::*;
    let push_f32 = |v: f32, out: &mut Vec<u32>| out.push(v.to_bits());
    let u16_at = |i: usize| u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]);
    let i16_at = |i: usize| i16::from_le_bytes([b[i * 2], b[i * 2 + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
    match fmt {
        Uint8 | Uint8x2 | Uint8x3 | Uint8x4 => {
            for &x in b {
                out.push(x as u32);
            }
        }
        Sint8 | Sint8x2 | Sint8x3 | Sint8x4 => {
            for &x in b {
                out.push((x as i8 as i32) as u32);
            }
        }
        Unorm8 | Unorm8x2 | Unorm8x3 | Unorm8x4 => {
            for &x in b {
                push_f32((x as f32) / 255.0, out);
            }
        }
        Snorm8 | Snorm8x2 | Snorm8x3 | Snorm8x4 => {
            for &x in b {
                push_f32(((x as i8 as f32) / 127.0).max(-1.0), out);
            }
        }
        Uint16 | Uint16x2 | Uint16x3 | Uint16x4 => {
            for i in 0..(b.len() / 2) {
                out.push(u16_at(i) as u32);
            }
        }
        Sint16 | Sint16x2 | Sint16x3 | Sint16x4 => {
            for i in 0..(b.len() / 2) {
                out.push((i16_at(i) as i32) as u32);
            }
        }
        Unorm16 | Unorm16x2 | Unorm16x3 | Unorm16x4 => {
            for i in 0..(b.len() / 2) {
                push_f32((u16_at(i) as f32) / 65535.0, out);
            }
        }
        Snorm16 | Snorm16x2 | Snorm16x3 | Snorm16x4 => {
            for i in 0..(b.len() / 2) {
                push_f32(((i16_at(i) as f32) / 32767.0).max(-1.0), out);
            }
        }
        Float16 | Float16x2 | Float16x3 | Float16x4 => {
            for i in 0..(b.len() / 2) {
                push_f32(f16_to_f32(u16_at(i)), out);
            }
        }
        Float32 | Float32x2 | Float32x3 | Float32x4 | Uint32 | Uint32x2 | Uint32x3 | Uint32x4
        | Sint32 | Sint32x2 | Sint32x3 | Sint32x4 => {
            for i in 0..(b.len() / 4) {
                out.push(u32_at(i));
            }
        }
        Unorm10_10_10_2 => {
            let v = u32_at(0);
            push_f32(((v & 0x3ff) as f32) / 1023.0, out);
            push_f32((((v >> 10) & 0x3ff) as f32) / 1023.0, out);
            push_f32((((v >> 20) & 0x3ff) as f32) / 1023.0, out);
            push_f32((((v >> 30) & 0x3) as f32) / 3.0, out);
        }
        Snorm10_10_10_2 => {
            // each field sign-extended from its width, then scaled to [-1, 1]
            let v = u32_at(0);
            let field = |shift: u32, bits: u32| ((v << (32 - shift - bits)) as i32 >> (32 - bits)) as f32;
            for (shift, bits) in [(0, 10), (10, 10), (20, 10), (30, 2)] {
                let max = ((1 << (bits - 1)) - 1) as f32;
                push_f32((field(shift, bits) / max).max(-1.0), out);
            }
        }
        Unorm8x4Bgra => {
            for x in [b[2], b[1], b[0], b[3]] {
                push_f32((x as f32) / 255.0, out);
            }
        }
    }
}

pub fn words_to_le_bytes(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 4);
    for &w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}
