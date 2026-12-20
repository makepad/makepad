//! VideoCore VII command lists. Wire fields follow docs/hw-specs/rpi5-v3d-71-gpu.md §4.
//! All addresses are GPU VAs. Field validation precedes any writes to the list.

use crate::enums::{
    BlendFactor, BlendMode, BufferToStore, CompareFunc, IndexType, InternalBpp,
    InternalDepthType, MemoryFormat, OutputImageFormat, PrimitiveMode, RenderTargetTypeClamp,
    StencilOp, VaryingFlagsAction, ZClipMode,
};
use crate::{Error, Result};
use alloc::vec::Vec;

/// Allocation block size shared by the binner and the tile list reader.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub enum BlockSize {
    B64 = 0,
    B128 = 1,
    B256 = 2,
}

/// Frame-wide tile SRAM and early depth settings.
#[derive(Clone, Copy, Debug)]
pub struct RenderConfig {
    pub targets: u8,
    pub multisample: bool,
    pub double_buffer: bool,
    pub depth: Option<InternalDepthType>,
    pub early_z_greater: bool,
    pub early_z_disable: bool,
    pub early_clear: bool,
}

impl Default for RenderConfig {
    fn default() -> Self {
        Self {
            targets: 1,
            multisample: false,
            double_buffer: false,
            depth: None,
            early_z_greater: false,
            early_z_disable: false,
            early_clear: false,
        }
    }
}

/// A surface and its tile-buffer transfer parameters.
#[derive(Clone, Copy, Debug)]
pub struct TileBuffer {
    pub buffer: BufferToStore,
    pub memory: MemoryFormat,
    pub format: OutputImageFormat,
    /// Row bytes for Raster, padded height in UIF blocks for UIF.
    pub stride: u32,
    pub height: u16,
    pub address: u32,
    pub flip_y: bool,
    /// 0 for sample zero, 1 for 4× resolve, 3 for all samples.
    pub decimate: u8,
    pub reverse: bool,
    pub swap_rb: bool,
}

impl Default for TileBuffer {
    fn default() -> Self {
        Self {
            buffer: BufferToStore::Rt0,
            memory: MemoryFormat::Raster,
            format: OutputImageFormat::Rgba8,
            stride: 0,
            height: 0,
            address: 0,
            flip_y: false,
            decimate: 0,
            reverse: false,
            swap_rb: false,
        }
    }
}

/// Rasterization, depth and fragment tests for one draw.
#[derive(Clone, Copy, Debug)]
pub struct CfgBits {
    pub forward: bool,
    pub reverse: bool,
    pub clockwise: bool,
    pub depth_offset: bool,
    pub line_rasterization: bool,
    pub depth_bounds: bool,
    pub oversample: u8,
    pub z_clamp: bool,
    pub wireframe: bool,
    pub depth_test: CompareFunc,
    pub depth_write: bool,
    pub stencil: bool,
    pub blend: bool,
    pub point_fill: bool,
    pub provoking_vertex: bool,
    pub z_clip: ZClipMode,
}

impl Default for CfgBits {
    fn default() -> Self {
        Self {
            forward: true,
            reverse: true,
            clockwise: false,
            depth_offset: false,
            line_rasterization: false,
            depth_bounds: false,
            oversample: 0,
            z_clamp: false,
            wireframe: false,
            depth_test: CompareFunc::Always,
            depth_write: false,
            stencil: false,
            blend: false,
            point_fill: false,
            provoking_vertex: false,
            z_clip: ZClipMode::None,
        }
    }
}

/// Stencil test and actions for either or both triangle orientations.
#[derive(Clone, Copy, Debug)]
pub struct Stencil {
    pub reference: u8,
    pub test_mask: u8,
    pub test: CompareFunc,
    pub stencil_fail: StencilOp,
    pub depth_fail: StencilOp,
    pub pass: StencilOp,
    pub front: bool,
    pub back: bool,
    pub write_mask: u8,
}

/// One component of a color or alpha blend equation.
#[derive(Clone, Copy, Debug)]
pub struct Blend {
    pub mode: BlendMode,
    pub src: BlendFactor,
    pub dst: BlendFactor,
}

impl Blend {
    fn bits(self) -> u32 {
        self.mode as u32 | (self.src as u32) << 4 | (self.dst as u32) << 8
    }
}

/// A group of 24 varying flags and how to initialize adjacent groups.
#[derive(Clone, Copy, Debug)]
pub struct VaryingFlags {
    pub group: u8,
    pub lower: VaryingFlagsAction,
    pub higher: VaryingFlagsAction,
    pub mask: u32,
}

impl VaryingFlags {
    fn bits(self) -> Result<u32> {
        if self.group >= 16 || self.mask >= 1 << 24 {
            return Err(Error::InvalidField);
        }
        Ok(self.group as u32 | (self.lower as u32) << 4
            | (self.higher as u32) << 6 | self.mask << 8)
    }
}

fn tile_size_bits([width, height]: [u8; 2]) -> Result<u32> {
    let encode = |pixels: u8| -> Result<u32> {
        match pixels {
            8 => Ok(0),
            16 => Ok(1),
            32 => Ok(2),
            64 => Ok(3),
            _ => Err(Error::InvalidField),
        }
    };
    Ok(encode(width)? | encode(height)? << 3)
}

/// Binning or rendering stream with packed, little-endian payloads.
#[derive(Debug, Default)]
pub struct CommandList {
    bytes: Vec<u8>,
}

impl CommandList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    fn byte(&mut self, opcode: u8, value: u8) {
        self.bytes.extend_from_slice(&[opcode, value]);
    }

    fn word(&mut self, opcode: u8, value: u32) {
        self.bytes.push(opcode);
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn pair(&mut self, opcode: u8, low: u32, high: u32) {
        self.word(opcode, low);
        self.bytes.extend_from_slice(&high.to_le_bytes());
    }

    pub fn halt(&mut self) { self.bytes.push(0); }
    pub fn nop(&mut self) { self.bytes.push(1); }
    pub fn flush(&mut self) { self.bytes.push(4); }
    pub fn flush_all_state(&mut self) { self.bytes.push(5); }
    pub fn start_tile_binning(&mut self) { self.bytes.push(6); }
    pub fn increment_semaphore(&mut self) { self.bytes.push(7); }
    pub fn wait_on_semaphore(&mut self) { self.bytes.push(8); }
    pub fn wait_for_previous_frame(&mut self) { self.bytes.push(9); }
    pub fn enable_z_only_rendering(&mut self) { self.bytes.push(10); }
    pub fn disable_z_only_rendering(&mut self) { self.bytes.push(11); }
    pub fn end_of_z_only_rendering_in_frame(&mut self) { self.bytes.push(12); }
    pub fn end_of_rendering(&mut self) { self.bytes.push(13); }
    pub fn wait_for_transform_feedback(&mut self, blocks: u8) { self.byte(14, blocks); }
    pub fn branch_to_auto_chained_sub_list(&mut self, address: u32) { self.word(15, address); }
    pub fn branch(&mut self, address: u32) { self.word(16, address); }
    pub fn branch_to_sub_list(&mut self, address: u32) { self.word(17, address); }
    pub fn return_from_sub_list(&mut self) { self.bytes.push(18); }
    pub fn flush_vcd_cache(&mut self) { self.bytes.push(19); }

    pub fn start_address_of_generic_tile_list(&mut self, start: u32, end: u32) {
        self.pair(20, start, end);
    }

    pub fn branch_to_implicit_tile_list(&mut self, set: u8) {
        self.byte(21, set);
    }

    pub fn branch_to_explicit_supertile(&mut self, x: u8, y: u8, number: u8, address: u32) {
        self.bytes.extend_from_slice(&[22, x, y, number]);
        self.bytes.extend_from_slice(&address.to_le_bytes());
    }

    pub fn supertile_coordinates(&mut self, x: u8, y: u8) {
        self.bytes.extend_from_slice(&[23, x, y]);
    }

    pub fn clear_render_targets(&mut self) { self.bytes.push(25); }
    pub fn end_of_loads(&mut self) { self.bytes.push(26); }
    pub fn end_of_tile_marker(&mut self) { self.bytes.push(27); }

    pub fn tile_coordinates(&mut self, x: u16, y: u16) -> Result<()> {
        if x >= 4096 || y >= 4096 {
            return Err(Error::InvalidField);
        }
        self.bytes.extend_from_slice(&[124, x as u8, (x >> 8) as u8 | (y << 4) as u8, (y >> 4) as u8]);
        Ok(())
    }

    pub fn tile_coordinates_implicit(&mut self) { self.bytes.push(125); }

    pub fn tile_list_initial_block_size(&mut self, size: BlockSize, auto_chain: bool) {
        self.byte(126, size as u8 | (auto_chain as u8) << 2);
    }

    pub fn number_of_layers(&mut self, layers: u16) -> Result<()> {
        if !(1..=256).contains(&layers) {
            return Err(Error::InvalidField);
        }
        self.byte(119, (layers - 1) as u8);
        Ok(())
    }

    /// The frame and tile dimensions are in pixels.
    pub fn tile_binning_mode_cfg(
        &mut self, width: u16, height: u16, tile: [u8; 2], initial: BlockSize, overflow: BlockSize,
    ) -> Result<()> {
        if width == 0 || height == 0 {
            return Err(Error::InvalidField);
        }
        let flags = (initial as u32) << 2 | (overflow as u32) << 4 | tile_size_bits(tile)? << 8;
        self.pair(120, flags, (width as u32 - 1) | (height as u32 - 1) << 16);
        Ok(())
    }

    pub fn tile_rendering_mode_cfg_common(
        &mut self, width: u16, height: u16, tile: [u8; 2], config: RenderConfig,
    ) -> Result<()> {
        if width == 0 || height == 0 || !(1..=8).contains(&config.targets) {
            return Err(Error::InvalidField);
        }
        let frame = (config.targets as u32 - 1) << 4 | (width as u32) << 8 | (height as u32) << 24;
        let flags = (height as u32) >> 8
            | (config.multisample as u32) << 10
            | (config.double_buffer as u32) << 11
            | (config.depth.is_none() as u32) << 12
            | (config.early_z_greater as u32) << 13
            | (config.early_z_disable as u32) << 14
            | (config.depth.unwrap_or(InternalDepthType::Depth32f) as u32) << 15
            | (config.early_clear as u32) << 19
            | tile_size_bits(tile)? << 20;
        self.pair(121, frame, flags);
        Ok(())
    }

    pub fn zs_clear_values(&mut self, z: f32, stencil: u8) {
        self.pair(121, 1 | (stencil as u32) << 8 | z.to_bits() << 16, z.to_bits() >> 16);
    }

    /// Emits all parts of an RT configuration, splitting wide clears at bits 32 and 72.
    pub fn render_target(
        &mut self, index: u8, base_64b: u16, stride: u8, bpp: InternalBpp,
        clamp: RenderTargetTypeClamp, clear: [u32; 4],
    ) -> Result<()> {
        if index >= 8 || base_64b >= 2048 || !(1..=128).contains(&stride) {
            return Err(Error::InvalidField);
        }
        let id = (index as u32) << 3;
        let layout = (base_64b as u32) << 7 | (stride as u32 - 1) << 18
            | (bpp as u32) << 25 | (clamp as u32) << 27;
        self.pair(121, id | 2 | layout, clear[0]);
        if bpp != InternalBpp::Bpp32 {
            self.pair(121, id | 3 | clear[1] << 24, clear[1] >> 8 | clear[2] << 24);
            self.pair(121, id | 4 | clear[2] & 0xffff_ff00, clear[3]);
        }
        Ok(())
    }

    /// Derives the supertile grid by rounding up the frame's tile counts.
    pub fn supertile_cfg(
        &mut self, frame_tiles: [u16; 2], supertile_tiles: [u16; 2],
        multicore: bool, raster: bool, lists: u8,
    ) -> Result<()> {
        let [w, h] = frame_tiles;
        let [sw, sh] = supertile_tiles;
        if !(1..=4095).contains(&w) || !(1..=4095).contains(&h)
            || !(1..=256).contains(&sw) || !(1..=256).contains(&sh)
            || !(1..=8).contains(&lists)
        {
            return Err(Error::InvalidField);
        }
        let cols = u8::try_from(w.div_ceil(sw)).map_err(|_| Error::InvalidField)?;
        let rows = u8::try_from(h.div_ceil(sh)).map_err(|_| Error::InvalidField)?;
        let grid = u32::from_le_bytes([(sw - 1) as u8, (sh - 1) as u8, cols, rows]);
        let flags = w as u32 | (h as u32) << 12 | (multicore as u32) << 24
            | (raster as u32) << 28 | (lists as u32 - 1) << 29;
        self.pair(122, grid, flags);
        Ok(())
    }

    pub fn tile_list_set_base(&mut self, set: u8, address: u32) -> Result<()> {
        if set >= 16 || address & 63 != 0 {
            return Err(Error::InvalidField);
        }
        self.word(123, address | set as u32);
        Ok(())
    }

    fn tile_transfer(
        &mut self, opcode: u8, surface: TileBuffer, dither: u8, bit18: bool,
    ) -> Result<()> {
        if surface.stride >= 1 << 20 || !matches!(surface.decimate, 0 | 1 | 3) || dither > 3 {
            return Err(Error::InvalidField);
        }
        let flags = surface.buffer as u32
            | (surface.memory as u32) << 4
            | (surface.flip_y as u32) << 7
            | (dither as u32) << 8
            | (surface.decimate as u32) << 10
            | (surface.format as u32) << 12
            | (bit18 as u32) << 18
            | (surface.reverse as u32) << 19
            | (surface.swap_rb as u32) << 20;
        self.pair(opcode, flags | surface.stride << 28, surface.stride >> 4 | (surface.height as u32) << 16);
        self.bytes.extend_from_slice(&surface.address.to_le_bytes());
        Ok(())
    }

    /// Dither mask bit 0 selects RGB, bit 1 selects alpha. Clear resets the tile after store.
    pub fn store_tile_buffer_general(&mut self, surface: TileBuffer, dither: u8, clear: bool) -> Result<()> {
        self.tile_transfer(29, surface, dither, clear)
    }

    pub fn load_tile_buffer_general(&mut self, surface: TileBuffer, force_alpha: bool) -> Result<()> {
        self.tile_transfer(30, surface, 0, force_alpha)
    }

    fn prim_list(&mut self, opcode: u8, format: u8, length: u32, value: u32) {
        self.byte(opcode, format);
        self.bytes.extend_from_slice(&length.to_le_bytes());
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn indexed_list(
        &mut self, opcode: u8, mode: PrimitiveMode, ty: IndexType, length: u32, restart: bool, value: u32,
    ) -> Result<()> {
        if length >= 1 << 31 {
            return Err(Error::InvalidField);
        }
        let format = mode as u8 | (ty as u8) << 6;
        self.prim_list(opcode, format, length | (restart as u32) << 31, value);
        Ok(())
    }

    /// The first index is an element offset into the current index buffer.
    pub fn indexed_prim_list(
        &mut self, mode: PrimitiveMode, ty: IndexType, count: u32, restart: bool, first: u32,
    ) -> Result<()> {
        self.indexed_list(32, mode, ty, count, restart, first)
    }

    pub fn indirect_indexed_instanced_prim_list(
        &mut self, mode: PrimitiveMode, ty: IndexType, records: u32, restart: bool,
        address: u32, stride_words: u8,
    ) -> Result<()> {
        self.indexed_list(33, mode, ty, records, restart, address)?;
        self.bytes.push(stride_words);
        Ok(())
    }

    pub fn indexed_instanced_prim_list(
        &mut self, mode: PrimitiveMode, ty: IndexType, count: u32, restart: bool,
        instances: u32, first: u32,
    ) -> Result<()> {
        self.indexed_list(34, mode, ty, count, restart, instances)?;
        self.bytes.extend_from_slice(&first.to_le_bytes());
        Ok(())
    }

    pub fn vertex_array_prims(&mut self, mode: PrimitiveMode, count: u32, first: u32) {
        self.prim_list(36, mode as u8, count, first);
    }

    pub fn indirect_vertex_array_instanced_prims(
        &mut self, mode: PrimitiveMode, records: u32, address: u32, stride_words: u8,
    ) {
        self.prim_list(37, mode as u8, records, address);
        self.bytes.push(stride_words);
    }

    pub fn vertex_array_instanced_prims(
        &mut self, mode: PrimitiveMode, count: u32, instances: u32, first: u32,
    ) {
        self.prim_list(38, mode as u8, count, instances);
        self.bytes.extend_from_slice(&first.to_le_bytes());
    }

    pub fn vertex_array_single_instance_prims(
        &mut self, mode: PrimitiveMode, count: u32, instance_id: u32, first: u32,
    ) {
        self.prim_list(39, mode as u8, count, instance_id);
        self.bytes.extend_from_slice(&first.to_le_bytes());
    }

    pub fn base_vertex_base_instance(&mut self, vertex: u32, instance: u32) {
        self.pair(43, vertex, instance);
    }

    pub fn index_buffer_setup(&mut self, address: u32, bytes: u32) {
        self.pair(44, address, bytes);
    }

    pub fn set_instance_id(&mut self, id: u32) { self.word(54, id); }
    pub fn set_primitive_id(&mut self, id: u32) { self.word(55, id); }

    pub fn prim_list_format(&mut self, mode: PrimitiveMode) {
        use PrimitiveMode::*;
        let value = match mode {
            Points | PointsTf => 0,
            Lines | LineLoop | LineStrip | LinesTf | LineLoopTf | LineStripTf => 1,
            Triangles | TrianglesTf => 2,
            TriangleStrip | TriangleFan | TriangleStripTf | TriangleFanTf => 2 | 0x80,
        };
        self.byte(56, value);
    }

    pub fn serial_number_list_start(&mut self, address: u32, size: BlockSize) -> Result<()> {
        if address & 63 != 0 {
            return Err(Error::InvalidField);
        }
        self.word(57, address | size as u32);
        Ok(())
    }

    pub fn gl_shader_state(&mut self, address: u32, attributes: u8) -> Result<()> {
        self.gl_shader_state_extended(address, attributes, false, false)
    }

    /// Selects the record layout with optional tessellation and geometry shader records.
    pub fn gl_shader_state_extended(
        &mut self, address: u32, attributes: u8, tessellation: bool, geometry: bool,
    ) -> Result<()> {
        if address & 31 != 0 || attributes >= 32 {
            return Err(Error::InvalidField);
        }
        let opcode = 64 | tessellation as u8 | (geometry as u8) << 1;
        self.word(opcode, address | attributes as u32);
        Ok(())
    }

    pub fn vcm_cache_size(&mut self, bin_batches: u8, render_batches: u8) -> Result<()> {
        if bin_batches >= 16 || render_batches >= 16 {
            return Err(Error::InvalidField);
        }
        self.byte(71, bin_batches | render_batches << 4);
        Ok(())
    }

    pub fn stencil_cfg(&mut self, state: Stencil) {
        let flags = state.reference as u32
            | (state.test_mask as u32) << 8
            | (state.test as u32) << 16
            | (state.stencil_fail as u32) << 19
            | (state.depth_fail as u32) << 22
            | (state.pass as u32) << 25
            | (state.front as u32) << 28
            | (state.back as u32) << 29;
        self.word(80, flags);
        self.bytes.push(state.write_mask);
    }

    pub fn blend_enables(&mut self, mask: u8) { self.byte(83, mask); }

    pub fn blend_cfg(&mut self, mask: u8, alpha: Blend, color: Blend) {
        self.word(84, alpha.bits() | color.bits() << 12 | (mask as u32) << 24);
    }

    /// RGBA components supplied as binary16 bit patterns.
    pub fn blend_constant_color(&mut self, rgba: [u16; 4]) {
        self.bytes.push(86);
        for channel in rgba {
            self.bytes.extend_from_slice(&channel.to_le_bytes());
        }
    }

    pub fn color_write_masks(&mut self, mask: u32) { self.word(87, mask); }
    pub fn zero_all_centroid_flags(&mut self) { self.bytes.push(88); }

    pub fn centroid_flags(&mut self, flags: VaryingFlags) -> Result<()> {
        self.word(89, flags.bits()?);
        Ok(())
    }

    pub fn sample_state(&mut self, mask: u8, coverage: f32) -> Result<()> {
        if mask >= 16 {
            return Err(Error::InvalidField);
        }
        self.word(91, mask as u32 | coverage.to_bits() & 0xffff_0000);
        Ok(())
    }

    pub fn occlusion_query_counter(&mut self, address: u32) { self.word(92, address); }

    pub fn depth_bounds_test_limits(&mut self, lower: f32, upper: f32) {
        self.pair(93, lower.to_bits(), upper.to_bits());
    }

    pub fn cfg_bits(&mut self, cfg: CfgBits) -> Result<()> {
        if cfg.oversample >= 4 {
            return Err(Error::InvalidField);
        }
        let faces = cfg.forward as u8
            | (cfg.reverse as u8) << 1
            | (cfg.clockwise as u8) << 2
            | (cfg.depth_offset as u8) << 3
            | (cfg.line_rasterization as u8) << 4
            | (cfg.depth_bounds as u8) << 5
            | cfg.oversample << 6;
        let depth = (cfg.z_clamp as u8) << 2
            | (cfg.wireframe as u8) << 3
            | (cfg.depth_test as u8) << 4
            | (cfg.depth_write as u8) << 7;
        let output = (cfg.stencil as u8) << 2
            | (cfg.blend as u8) << 3
            | (cfg.point_fill as u8) << 4
            | (cfg.provoking_vertex as u8) << 5
            | (cfg.z_clip as u8) << 6;
        self.bytes.extend_from_slice(&[96, faces, depth, output]);
        Ok(())
    }

    pub fn zero_all_flat_shade_flags(&mut self) { self.bytes.push(97); }

    pub fn flat_shade_flags(&mut self, flags: VaryingFlags) -> Result<()> {
        self.word(98, flags.bits()?);
        Ok(())
    }

    pub fn zero_all_non_perspective_flags(&mut self) { self.bytes.push(99); }

    pub fn non_perspective_flags(&mut self, flags: VaryingFlags) -> Result<()> {
        self.word(100, flags.bits()?);
        Ok(())
    }

    pub fn point_size(&mut self, size: f32) { self.word(104, size.to_bits()); }
    pub fn line_width(&mut self, width: f32) { self.word(105, width.to_bits()); }

    pub fn depth_offset(&mut self, factor: f32, units: f32, limit: f32) {
        let truncated = factor.to_bits() >> 16 | units.to_bits() & 0xffff_0000;
        self.pair(106, truncated, limit.to_bits());
    }

    pub fn clip_window(&mut self, x: u16, y: u16, width: u16, height: u16) {
        self.pair(107, x as u32 | (y as u32) << 16, width as u32 | (height as u32) << 16);
    }

    /// Fine offsets are unsigned pixel values with 8 fractional bits on the wire.
    pub fn viewport_offset(&mut self, x: f32, y: f32, coarse_x: i16, coarse_y: i16) -> Result<()> {
        let encode = |fine: f32, coarse: i16| {
            let scaled = (fine as f64 * 256.0 + 0.5) as u32;
            if !(0.0..16384.0).contains(&fine) || scaled >= 1 << 22 || !(-512..512).contains(&coarse) {
                return Err(Error::InvalidField);
            }
            Ok(scaled | (coarse as u32) << 22)
        };
        self.pair(108, encode(x, coarse_x)?, encode(y, coarse_y)?);
        Ok(())
    }

    pub fn clipper_z_min_max_clipping_planes(&mut self, min: f32, max: f32) {
        self.pair(109, min.to_bits(), max.to_bits());
    }

    /// Converts the signed viewport half-extents in pixels into 1/64th-pixel units.
    pub fn clipper_xy_scaling(&mut self, half_w: f32, half_h: f32) {
        self.pair(110, (half_w * 64.0).to_bits(), (half_h * 64.0).to_bits());
    }

    pub fn clipper_z_scale_and_offset(&mut self, scale: f32, offset: f32) {
        self.pair(111, scale.to_bits(), offset.to_bits());
    }

    pub fn clipper_z_scale_and_offset_no_guardband(&mut self, scale: f32, offset: f32) {
        self.pair(112, scale.to_bits(), offset.to_bits());
    }
}

#[cfg(test)]
mod tests;
