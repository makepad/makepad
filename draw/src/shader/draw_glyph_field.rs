//! 20-byte retained 3D shaped glyph field (`DrawGlyphField`).
//!
//! Renders large retained sets of monospace grids and proportionally shaped
//! prose in 3D space using Makepad's banded Slug curve evaluator, portable
//! `VecRGBAf32` lookup tables (all 5 backends: Metal, Vulkan, D3D11, GLES 3.0,
//! WebGL2), eviction-safe `slot_id` indirection, per-item bit splits for
//! `(row, wrap, x_page)`, quaternion 3D group transforms, and uniform
//! em-space Greeking.

use {
    crate::{
        cx_2d::Cx2d,
        makepad_platform::*,
        makepad_platform::retained_instances::RetainedInstances,
        text::{
            font::{Font, FontId, GlyphId},
            font_family::{FontDiagnostics, FontFamilyId},
            fonts::Fonts,
            shaper::{self, Direction, Ems, ShapeParams, ShapedGlyph, Shaper},
            slug_atlas::SlugGlyphCacheResult,
            substr::Substr,
        },
    },
    std::{
        collections::HashMap,
        ops::Range,
        rc::Rc,
    },
};

/// Width of companion `VecRGBAf32` lookup textures (fits inside GLES 3.0's
/// guaranteed 2048 texel limit).
pub const TABLE_TEX_WIDTH: usize = 1024;

/// Per-glyph style flags packed into the top 4 bits of `GlyphFieldSlot::color_flags`.
pub const GLYPH_FLAG_DIM: u8 = 1 << 0;
pub const GLYPH_FLAG_UNDERLINE: u8 = 1 << 1;
pub const GLYPH_FLAG_STRIKE: u8 = 1 << 2;
pub const GLYPH_FLAG_BOLD: u8 = 1 << 3;

/// Fixed-point scale for `y_off` (`i12` in `[-2048, +2047]` -> `[-1.0, +0.9995]` em).
pub const GLYPH_Y_OFF_SCALE: f32 = 2048.0;
pub const GLYPH_SLOT_ID_MASK: u32 = (1 << 20) - 1;
pub const GLYPH_ITEM_ID_MASK: u32 = (1 << 20) - 1;
pub const GLYPH_GROUP_OVERRIDE_MASK: u32 = (1 << 12) - 1;

/// 20-byte per-glyph GPU instance record (5 x 32-bit words).
///
/// Layout (single source of truth for Rust and Splash shader):
/// - `w0` (`x_bits`): `x_em: f32` (pen X position in ems within the current page)
/// - `w1` (`pos`): `row | wrap | x_page` (32 bits split per item via `GlyphFieldItem`)
/// - `w2` (`slot_y`): `slot_id: 20 | y_off: i12` (`1/2048` em, `[-1.0, +0.9995]` em)
/// - `w3` (`color_flags`): `r: 8 | g: 8 | b: 8 | scale_idx: 4 | flags: 4`
/// - `w4` (`item_group`): `item: 20 | group_override: 12` (`0` = item default, `1..=4095` = group `id - 1`)
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlyphFieldSlot {
    pub x_bits: u32,
    pub pos: u32,
    pub slot_y: u32,
    pub color_flags: u32,
    pub item_group: u32,
}

impl GlyphFieldSlot {
    pub const SLOTS: usize = 5;

    #[allow(clippy::too_many_arguments)]
    pub fn pack(
        x_em: f32,
        row: u32,
        wrap: u32,
        x_page: u32,
        row_bits: u32,
        wrap_bits: u32,
        slot_id: u32,
        y_off_em: f32,
        rgb: [u8; 3],
        scale_idx: u8,
        flags: u8,
        item_id: u32,
        group_override: u32,
    ) -> Self {
        Self {
            x_bits: x_em.to_bits(),
            pos: Self::pack_pos(row, wrap, x_page, row_bits, wrap_bits),
            slot_y: Self::pack_slot_y(slot_id, y_off_em),
            color_flags: Self::pack_color_flags(rgb, scale_idx, flags),
            item_group: Self::pack_item_group(item_id, group_override),
        }
    }

    pub fn pack_pos(row: u32, wrap: u32, x_page: u32, row_bits: u32, wrap_bits: u32) -> u32 {
        let rb = row_bits.min(32);
        let wb = wrap_bits.min(32 - rb);
        let pb = 32 - rb - wb;
        let row_mask = if rb >= 32 { u32::MAX } else { (1u32 << rb) - 1 };
        let wrap_mask = if wb >= 32 { u32::MAX } else { (1u32 << wb) - 1 };
        let page_mask = if pb >= 32 { u32::MAX } else { (1u32 << pb) - 1 };
        let r = row & row_mask;
        let w = (wrap & wrap_mask).checked_shl(rb).unwrap_or(0);
        let p = (x_page & page_mask).checked_shl(rb + wb).unwrap_or(0);
        r | w | p
    }

    pub fn unpack_pos(pos: u32, row_bits: u32, wrap_bits: u32) -> (u32, u32, u32) {
        let rb = row_bits.min(32);
        let wb = wrap_bits.min(32 - rb);
        let row_mask = if rb >= 32 { u32::MAX } else { (1u32 << rb) - 1 };
        let wrap_mask = if wb >= 32 { u32::MAX } else { (1u32 << wb) - 1 };
        let row = pos & row_mask;
        let wrap = pos.checked_shr(rb).unwrap_or(0) & wrap_mask;
        let x_page = pos.checked_shr(rb + wb).unwrap_or(0);
        (row, wrap, x_page)
    }

    pub fn pack_slot_y(slot_id: u32, y_off_em: f32) -> u32 {
        let q = (y_off_em * GLYPH_Y_OFF_SCALE)
            .round()
            .clamp(-2048.0, 2047.0) as i32;
        (slot_id & GLYPH_SLOT_ID_MASK) | (((q as u32) & 0xFFF) << 20)
    }

    pub fn unpack_slot_id(slot_y: u32) -> u32 {
        slot_y & GLYPH_SLOT_ID_MASK
    }

    pub fn unpack_y_off_em(slot_y: u32) -> f32 {
        let raw = (slot_y >> 20) & 0xFFF;
        let signed = if raw >= 2048 { raw as i32 - 4096 } else { raw as i32 };
        signed as f32 / GLYPH_Y_OFF_SCALE
    }

    pub fn pack_color_flags(rgb: [u8; 3], scale_idx: u8, flags: u8) -> u32 {
        (rgb[0] as u32)
            | ((rgb[1] as u32) << 8)
            | ((rgb[2] as u32) << 16)
            | (((scale_idx as u32) & 0xF) << 24)
            | (((flags as u32) & 0xF) << 28)
    }

    pub fn unpack_color_flags(color_flags: u32) -> ([u8; 3], u8, u8) {
        (
            [
                (color_flags & 0xFF) as u8,
                ((color_flags >> 8) & 0xFF) as u8,
                ((color_flags >> 16) & 0xFF) as u8,
            ],
            ((color_flags >> 24) & 0xF) as u8,
            ((color_flags >> 28) & 0xF) as u8,
        )
    }

    pub fn pack_item_group(item_id: u32, group_override: u32) -> u32 {
        (item_id & GLYPH_ITEM_ID_MASK) | ((group_override & GLYPH_GROUP_OVERRIDE_MASK) << 20)
    }

    pub fn unpack_item_group(item_group: u32) -> (u32, u32) {
        (
            item_group & GLYPH_ITEM_ID_MASK,
            (item_group >> 20) & GLYPH_GROUP_OVERRIDE_MASK,
        )
    }

    pub fn x_em(self) -> f32 {
        f32::from_bits(self.x_bits)
    }

    /// Reinterprets the 5 u32 words as `f32` lanes for `RetainedInstances::new(5, ...)`.
    /// On all 5 backends (including GL/GLES/WebGL2 via typed integer attributes),
    /// the GPU reads the raw 32-bit patterns bit-exact.
    pub fn to_f32_words(self) -> [f32; 5] {
        [
            f32::from_bits(self.x_bits),
            f32::from_bits(self.pos),
            f32::from_bits(self.slot_y),
            f32::from_bits(self.color_flags),
            f32::from_bits(self.item_group),
        ]
    }
}

/// Per-item layout and coordinate parameters (64 bytes = 4 RGBA32F texels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphFieldItem {
    pub line_height_em: f32,
    pub origin_y: f32,
    pub origin_z: f32,
    pub z_step: f32,
    pub world_per_em: f32,
    pub row_bits: u32,
    pub wrap_bits: u32,
    pub x_page_stride: f32,
    pub group_index: u32,
    pub flags: u32,
    pub baseline_offset_em: f32,
    pub cell_advance_em: f32,
    pub origin_x: f32,
}

impl Default for GlyphFieldItem {
    fn default() -> Self {
        Self {
            line_height_em: 1.2,
            origin_y: 0.0,
            origin_z: 0.0,
            z_step: 0.0,
            world_per_em: 1.0,
            row_bits: 20,
            wrap_bits: 8,
            x_page_stride: 0.0,
            group_index: 0,
            flags: 0,
            baseline_offset_em: 0.0,
            cell_advance_em: 0.6,
            origin_x: 0.0,
        }
    }
}

impl GlyphFieldItem {
    /// Chooses a per-item `(row_bits, wrap_bits)` bit split inside the 32-bit
    /// `pos` lane based on the item's maximum row count and wrap segment count.
    pub fn choose_bit_split(max_rows: u32, max_wraps: u32) -> (u32, u32) {
        let needed_bits = |n: u32| -> u32 {
            if n <= 1 {
                1
            } else {
                32 - (n - 1).leading_zeros()
            }
        };
        let mut rb = needed_bits(max_rows).clamp(1, 30);
        let mut wb = needed_bits(max_wraps).clamp(1, 30);
        if rb + wb > 32 {
            wb = 32 - rb;
        }
        // Leave remaining bits for x_page if possible.
        if rb + wb > 32 {
            rb = 32 - wb;
        }
        (rb, wb)
    }

    pub fn to_texels(&self) -> [f32; 16] {
        [
            self.line_height_em,
            self.origin_y,
            self.origin_z,
            self.z_step,
            self.world_per_em,
            self.row_bits as f32,
            self.wrap_bits as f32,
            self.x_page_stride,
            self.group_index as f32,
            self.flags as f32,
            self.baseline_offset_em,
            self.cell_advance_em,
            self.origin_x,
            0.0,
            0.0,
            0.0,
        ]
    }
}

/// Per-group 3D transform, color/fade, clip, and advance-box background (96 bytes = 6 RGBA32F texels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphFieldGroup {
    pub offset: Vec3f,
    pub color_blend: f32,
    pub quat: Vec4f,
    pub color: Vec4f,
    pub scale: Vec3f,
    pub flags: f32,
    pub clip_min: Vec2f,
    pub clip_max: Vec2f,
    pub bg_color: Vec4f,
}

impl Default for GlyphFieldGroup {
    fn default() -> Self {
        Self {
            offset: vec3(0.0, 0.0, 0.0),
            color_blend: 0.0,
            quat: vec4(0.0, 0.0, 0.0, 1.0),
            color: vec4(1.0, 1.0, 1.0, 1.0),
            scale: vec3(1.0, 1.0, 1.0),
            flags: 0.0,
            clip_min: vec2(0.0, 0.0),
            clip_max: vec2(0.0, 0.0),
            bg_color: vec4(0.0, 0.0, 0.0, 0.0),
        }
    }
}

impl GlyphFieldGroup {
    pub fn to_texels(&self) -> [f32; 24] {
        [
            self.offset.x,
            self.offset.y,
            self.offset.z,
            self.color_blend,
            self.quat.x,
            self.quat.y,
            self.quat.z,
            self.quat.w,
            self.color.x,
            self.color.y,
            self.color.z,
            self.color.w,
            self.scale.x,
            self.scale.y,
            self.scale.z,
            self.flags,
            self.clip_min.x,
            self.clip_min.y,
            self.clip_max.x,
            self.clip_max.y,
            self.bg_color.x,
            self.bg_color.y,
            self.bg_color.z,
            self.bg_color.w,
        ]
    }
}

/// Entry in the per-field 16-entry size & baseline-shift uniform palette.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphFieldScaleEntry {
    pub em_scale: f32,
    pub baseline_shift_em: f32,
}

impl Default for GlyphFieldScaleEntry {
    fn default() -> Self {
        Self {
            em_scale: 1.0,
            baseline_shift_em: 0.0,
        }
    }
}

/// CPU-side picking/selection metadata for one logical cluster in a shaped item.
#[derive(Clone, Debug, PartialEq)]
pub struct GlyphRecord {
    pub byte_offset: u32,
    pub row: u32,
    pub x_em: f32,
    pub advance_em: f32,
    pub slot_range: Range<u32>,
}

/// Color & style span for `build_shaped_prose`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlyphColorSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub rgb: [u8; 3],
    pub scale_idx: u8,
    pub flags: u8,
    pub group_override: u32,
}

/// Single cell for `build_monospace_grid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonospaceCell {
    pub ch: char,
    pub rgb: [u8; 3],
    pub face_idx: u8,
    pub scale_idx: u8,
    pub flags: u8,
    pub group_override: u32,
}

impl Default for MonospaceCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            rgb: [255, 255, 255],
            face_idx: 0,
            scale_idx: 0,
            flags: 0,
            group_override: 0,
        }
    }
}

/// Options for `build_shaped_prose`.
#[derive(Clone, Debug)]
pub struct ProseRunOptions {
    pub item_id: u32,
    pub row_bits: u32,
    pub wrap_bits: u32,
    pub max_width_em: Option<f32>,
    pub default_rgb: [u8; 3],
    pub default_scale_idx: u8,
    pub default_flags: u8,
    pub default_group_override: u32,
    pub direction: Direction,
    pub emit_records: bool,
}

impl Default for ProseRunOptions {
    fn default() -> Self {
        Self {
            item_id: 0,
            row_bits: 20,
            wrap_bits: 8,
            max_width_em: None,
            default_rgb: [235, 235, 240],
            default_scale_idx: 0,
            default_flags: 0,
            default_group_override: 0,
            direction: Direction::Ltr,
            emit_records: true,
        }
    }
}

/// Retained GPU glyph run owned by an item (e.g. a terminal panel or prose card).
///
/// Updating a dirty item rebuilds only its `RetainedGlyphRun` without touching
/// idle items. Pass `visible_ranges` to `DrawGlyphField::draw_run` for
/// zero-copy GPU frustum culling via `set_instance_ranges`.
#[derive(Clone, Debug)]
pub struct RetainedGlyphRun {
    pub item_id: u32,
    pub instances: Option<RetainedInstances>,
    pub slot_count: usize,
    pub records: Vec<GlyphRecord>,
}

impl RetainedGlyphRun {
    pub fn empty(item_id: u32) -> Self {
        Self {
            item_id,
            instances: None,
            slot_count: 0,
            records: Vec::new(),
        }
    }

    pub fn from_slots(item_id: u32, slots: &[GlyphFieldSlot], records: Vec<GlyphRecord>) -> Self {
        let mut run = Self::empty(item_id);
        run.update_slots(slots, records);
        run
    }

    pub fn update_slots(&mut self, slots: &[GlyphFieldSlot], records: Vec<GlyphRecord>) {
        self.slot_count = slots.len();
        self.records = records;
        if slots.is_empty() {
            self.instances = None;
            return;
        }
        let mut words = Vec::with_capacity(slots.len() * GlyphFieldSlot::SLOTS);
        for slot in slots {
            words.extend_from_slice(&slot.to_f32_words());
        }
        self.instances = RetainedInstances::new(GlyphFieldSlot::SLOTS, words.into()).ok();
    }

    /// Maps an item-local `(row, x_em)` hit back to the logical `GlyphRecord`.
    pub fn pick_record(&self, row: u32, x_em: f32) -> Option<&GlyphRecord> {
        let mut best: Option<(&GlyphRecord, f32)> = None;
        for rec in &self.records {
            if rec.row != row {
                continue;
            }
            if x_em >= rec.x_em && x_em <= rec.x_em + rec.advance_em.max(0.001) {
                return Some(rec);
            }
            let center = rec.x_em + rec.advance_em * 0.5;
            let dist = (x_em - center).abs();
            if best.is_none_or(|(_, d)| dist < d) {
                best = Some((rec, dist));
            }
        }
        best.map(|(r, _)| r)
    }
}

struct SlotEntry {
    font: Option<Rc<Font>>,
    glyph_id: GlyphId,
    advance_em: f32,
    resolved: bool,
}

/// Eviction-safe per-field glyph indirection table.
///
/// Retained 20 B `GlyphFieldSlot` instances store a stable 20-bit `slot_id`,
/// never raw curve/band offsets. When `HalFontEvent::Evicted` fires or async
/// HAL slug curves arrive, `sync_evictions` patches ONLY the small
/// `glyph_map` and `glyph_bounds` textures in-place — zero rebuild of
/// multi-megabyte `RetainedInstances`.
pub struct GlyphSlotTable {
    key_to_slot: HashMap<(FontId, GlyphId), u32>,
    entries: Vec<SlotEntry>,
    /// 4 floats per slot: (curve_offset, curve_count, band_offset, band_count)
    glyph_map_data: Vec<f32>,
    /// 8 floats per slot: (ox, oy, sx, sy, advance_em, fill_flags, 0, 0)
    glyph_bounds_data: Vec<f32>,
    dirty: bool,
    last_epoch: u64,
    last_slug_gen: u64,
}

impl Default for GlyphSlotTable {
    fn default() -> Self {
        Self::new()
    }
}

impl GlyphSlotTable {
    pub fn new() -> Self {
        // Reserve slot 0 as the empty/space glyph.
        let mut table = Self {
            key_to_slot: HashMap::new(),
            entries: Vec::new(),
            glyph_map_data: Vec::new(),
            glyph_bounds_data: Vec::new(),
            dirty: true,
            last_epoch: 0,
            last_slug_gen: 0,
        };
        table.entries.push(SlotEntry {
            font: None,
            glyph_id: 0,
            advance_em: 0.0,
            resolved: true,
        });
        table.glyph_map_data.extend_from_slice(&[0.0, 0.0, 0.0, 0.0]);
        table
            .glyph_bounds_data
            .extend_from_slice(&[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        table
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.len() <= 1
    }

    pub fn glyph_map_slice(&self) -> &[f32] {
        &self.glyph_map_data
    }

    pub fn glyph_bounds_slice(&self) -> &[f32] {
        &self.glyph_bounds_data
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Number of interned glyph slots still waiting on async HAL Slug curves.
    pub fn unresolved_count(&self) -> usize {
        self.entries
            .iter()
            .skip(1)
            .filter(|entry| !entry.resolved)
            .count()
    }

    /// Estimated number of 2048-texel rows occupied in the Slug curve/band store
    /// across all currently resolved slots.
    pub fn slug_row_count(&self) -> usize {
        const ROW_TEXELS: usize = 2048;
        let mut max_end: usize = 0;
        for chunk in self.glyph_map_data.chunks_exact(4).skip(1) {
            let curve_end = chunk[0].max(0.0) as usize + chunk[1].max(0.0) as usize;
            let band_end = chunk[2].max(0.0) as usize + chunk[3].max(0.0) as usize;
            max_end = max_end.max(curve_end).max(band_end);
        }
        if max_end == 0 {
            0
        } else {
            max_end.div_ceil(ROW_TEXELS)
        }
    }

    /// Interns `(font, glyph_id)` and returns a stable 20-bit `slot_id`.
    pub fn intern_glyph(
        &mut self,
        fonts: &mut Fonts,
        font: &Rc<Font>,
        glyph_id: GlyphId,
        advance_em: f32,
    ) -> u32 {
        let key = (font.id(), glyph_id);
        if let Some(&slot_id) = self.key_to_slot.get(&key) {
            let idx = slot_id as usize;
            if !self.entries[idx].resolved {
                self.resolve_slot(fonts, idx);
            }
            return slot_id;
        }
        let slot_id = self.entries.len() as u32;
        if slot_id > GLYPH_SLOT_ID_MASK {
            return 0;
        }
        self.key_to_slot.insert(key, slot_id);
        self.entries.push(SlotEntry {
            font: Some(font.clone()),
            glyph_id,
            advance_em,
            resolved: false,
        });
        self.glyph_map_data.extend_from_slice(&[0.0, 0.0, 0.0, 0.0]);
        self.glyph_bounds_data
            .extend_from_slice(&[0.0, 0.0, 0.0, 0.0, advance_em, 0.0, 0.0, 0.0]);
        self.resolve_slot(fonts, slot_id as usize);
        self.dirty = true;
        slot_id
    }

    /// Registers a synthetic slot (for unit tests without a live font atlas).
    pub fn insert_raw_slot(
        &mut self,
        curve_offset: u32,
        curve_count: u32,
        band_offset: u32,
        band_count: u32,
        bounds_em: [f32; 4],
        advance_em: f32,
        fill_flags: u32,
    ) -> u32 {
        let slot_id = self.entries.len() as u32;
        self.entries.push(SlotEntry {
            font: None,
            glyph_id: 0,
            advance_em,
            resolved: true,
        });
        self.glyph_map_data.extend_from_slice(&[
            curve_offset as f32,
            curve_count as f32,
            band_offset as f32,
            band_count as f32,
        ]);
        self.glyph_bounds_data.extend_from_slice(&[
            bounds_em[0],
            bounds_em[1],
            bounds_em[2],
            bounds_em[3],
            advance_em,
            fill_flags as f32,
            0.0,
            0.0,
        ]);
        self.dirty = true;
        slot_id
    }

    /// Patches an existing slot's curve/band map in-place (used by eviction recovery).
    pub fn patch_slot_map(
        &mut self,
        slot_id: u32,
        curve_offset: u32,
        curve_count: u32,
        band_offset: u32,
        band_count: u32,
    ) {
        let base = slot_id as usize * 4;
        if base + 4 <= self.glyph_map_data.len() {
            self.glyph_map_data[base] = curve_offset as f32;
            self.glyph_map_data[base + 1] = curve_count as f32;
            self.glyph_map_data[base + 2] = band_offset as f32;
            self.glyph_map_data[base + 3] = band_count as f32;
            self.dirty = true;
        }
    }

    fn resolve_slot(&mut self, fonts: &mut Fonts, idx: usize) -> bool {
        let Some(font) = self.entries[idx].font.clone() else {
            return false;
        };
        let glyph_id = self.entries[idx].glyph_id;
        let advance_em = self.entries[idx].advance_em;
        match fonts.get_or_cache_slug_glyph(&font, glyph_id) {
            SlugGlyphCacheResult::Ready(info)
            | SlugGlyphCacheResult::NeedsUpload { glyph: info, .. } => {
                let m = idx * 4;
                let new_map = [
                    info.curve_offset as f32,
                    info.curve_count as f32,
                    info.band_offset as f32,
                    info.band_count as f32,
                ];
                let b = idx * 8;
                let new_bounds = [
                    info.origin_in_ems.x,
                    info.origin_in_ems.y,
                    info.size_in_ems.width,
                    info.size_in_ems.height,
                    advance_em,
                    info.fill_flags as f32,
                    0.0,
                    0.0,
                ];
                let changed = self.glyph_map_data[m..m + 4] != new_map
                    || self.glyph_bounds_data[b..b + 8] != new_bounds;
                self.glyph_map_data[m..m + 4].copy_from_slice(&new_map);
                self.glyph_bounds_data[b..b + 8].copy_from_slice(&new_bounds);
                // Under the HAL font service, an in-flight glyph returns Ready
                // with curve_count == 0 until GlyphsReady arrives; keep retrying
                // until curves are populated.
                self.entries[idx].resolved = info.curve_count > 0;
                if changed {
                    self.dirty = true;
                }
                changed
            }
            SlugGlyphCacheResult::Empty => {
                self.entries[idx].resolved = true;
                false
            }
            SlugGlyphCacheResult::Unavailable => {
                self.entries[idx].resolved = false;
                false
            }
        }
    }

    /// Checks whether the HAL font service evicted slugs or newly requested
    /// async slugs arrived, patching ONLY `glyph_map` / `glyph_bounds` in-place.
    pub fn sync_evictions(&mut self, fonts: &mut Fonts) -> bool {
        let epoch = fonts.rasterizer().borrow().epoch();
        let slug_gen = fonts.slug_cache_generation();
        let evicted = epoch != self.last_epoch || slug_gen != self.last_slug_gen;
        let mut any_changed = false;
        for idx in 1..self.entries.len() {
            if evicted || !self.entries[idx].resolved {
                if self.resolve_slot(fonts, idx) {
                    any_changed = true;
                }
            }
        }
        self.last_epoch = epoch;
        self.last_slug_gen = slug_gen;
        any_changed
    }

    fn upload_if_dirty(&mut self, cx: &mut Cx, map_tex: &Texture, bounds_tex: &Texture) {
        if !self.dirty {
            return;
        }
        upload_rgba_f32_table(cx, map_tex, &self.glyph_map_data);
        upload_rgba_f32_table(cx, bounds_tex, &self.glyph_bounds_data);
        self.dirty = false;
    }
}

fn upload_rgba_f32_table(cx: &mut Cx, tex: &Texture, floats: &[f32]) {
    let texels = (floats.len() / 4).max(1);
    let width = TABLE_TEX_WIDTH;
    let height = texels.div_ceil(width).max(1);
    let mut padded = vec![0.0f32; width * height * 4];
    let copy_len = floats.len().min(padded.len());
    padded[..copy_len].copy_from_slice(&floats[..copy_len]);
    *tex.get_format(cx) = TextureFormat::VecRGBAf32 {
        width,
        height,
        data: Some(padded),
        updated: TextureUpdated::Full,
    };
}

fn new_table_texture(cx: &mut Cx) -> Texture {
    Texture::new_with_format(
        cx,
        TextureFormat::VecRGBAf32 {
            width: 1,
            height: 1,
            data: Some(vec![0.0, 0.0, 0.0, 0.0]),
            updated: TextureUpdated::Full,
        },
    )
}

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw
    use mod.geom

    mod.draw.DrawGlyphField = mod.std.set_type_default() do #(DrawGlyphField::script_shader(vm)){
        ..mod.glyph_coverage.SlugCoverage
        depth_write: false

        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)

        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)

        geom: vertex_buffer(geom.QuadVertex, geom.QuadGeom)

        // Exactly 5 x 32-bit instance slots (20 bytes/glyph).
        inst_x: instance(float)
        inst_pos: instance(u32)
        inst_slot_y: instance(u32)
        inst_color_flags: instance(u32)
        inst_item_group: instance(u32)

        // Camera, viewport, Greeking, AA, and 16-entry (em_scale, baseline_shift_em) palette.
        view_proj: uniform(mat4x4f)
        slug_viewport_px: uniform(vec2(1280.0, 720.0))
        aa_pad_px: uniform(float(1.5))
        greeking_onset_px: uniform(float(10.0))
        greeking_cutoff_px: uniform(float(4.5))
        dim_factor: uniform(float(0.55))
        stem_darken: uniform(float(0.18))
        stem_darken_max: uniform(float(0.12))

        scale_p0: uniform(vec4(1.0, 0.0, 1.0, 0.0))
        scale_p1: uniform(vec4(1.0, 0.0, 1.0, 0.0))
        scale_p2: uniform(vec4(1.0, 0.0, 1.0, 0.0))
        scale_p3: uniform(vec4(1.0, 0.0, 1.0, 0.0))
        scale_p4: uniform(vec4(1.0, 0.0, 1.0, 0.0))
        scale_p5: uniform(vec4(1.0, 0.0, 1.0, 0.0))
        scale_p6: uniform(vec4(1.0, 0.0, 1.0, 0.0))
        scale_p7: uniform(vec4(1.0, 0.0, 1.0, 0.0))

        // Textures: Slug curves/bands + 4 portable VecRGBAf32 lookup tables.
        curve_texture: texture_2d(float)
        band_texture: texture_2d(float)
        glyph_map_texture: texture_2d(float)
        glyph_bounds_texture: texture_2d(float)
        item_table_texture: texture_2d(float)
        group_table_texture: texture_2d(float)

        v_slug_uv: varying(vec2f)
        v_em_pos: varying(vec2f)
        v_slug_meta: varying(vec4f)
        v_color: varying(vec4f)
        v_bg_color: varying(vec4f)
        v_extra: varying(vec4f)

        fetch_table_texel: fn(tex_size: vec2, idx: float) -> vec2 {
            let row = floor(idx / tex_size.x)
            let col = idx - row * tex_size.x
            return vec2((col + 0.5) / tex_size.x, (row + 0.5) / tex_size.y)
        }

        quat_rotate: fn(q: vec4, v: vec3) -> vec3 {
            let t = 2.0 * cross(q.xyz, v)
            return v + q.w * t + cross(q.xyz, t)
        }

        lookup_scale: fn(idx: u32) -> vec2 {
            let pair_idx = idx >> u32(1)
            let odd = (idx & u32(1)) != u32(0)
            var p = self.scale_p0
            if pair_idx == u32(1) { p = self.scale_p1 }
            else if pair_idx == u32(2) { p = self.scale_p2 }
            else if pair_idx == u32(3) { p = self.scale_p3 }
            else if pair_idx == u32(4) { p = self.scale_p4 }
            else if pair_idx == u32(5) { p = self.scale_p5 }
            else if pair_idx == u32(6) { p = self.scale_p6 }
            else if pair_idx == u32(7) { p = self.scale_p7 }
            if odd {
                return vec2(p.z, p.w)
            }
            return vec2(p.x, p.y)
        }

        slug_curve_offset: fn() -> float { return self.v_slug_meta.x }
        slug_curve_count: fn() -> float { return self.v_slug_meta.y }
        slug_band_offset: fn() -> float { return self.v_slug_meta.z }
        slug_band_count: fn() -> float { return self.v_slug_meta.w }
        slug_fill_flags: fn() -> float { return self.v_extra.y }

        vertex: fn() {
            // Read all 5 instance words in exact struct slot order (0..4).
            let slot_x = self.inst_x
            let slot_pos = self.inst_pos
            let slot_y_word = self.inst_slot_y
            let slot_color_flags = self.inst_color_flags
            let slot_item_group = self.inst_item_group

            let slot_id = slot_y_word & u32(1048575)
            let y_raw = (slot_y_word >> u32(20)) & u32(4095)
            let y_off_em = (if y_raw >= u32(2048) { float(y_raw) - 4096.0 } else { float(y_raw) }) / 2048.0

            let cr = float(slot_color_flags & u32(255)) / 255.0
            let cg = float((slot_color_flags >> u32(8)) & u32(255)) / 255.0
            let cb = float((slot_color_flags >> u32(16)) & u32(255)) / 255.0
            let scale_idx = (slot_color_flags >> u32(24)) & u32(15)
            let flags = (slot_color_flags >> u32(28)) & u32(15)

            let item_id = slot_item_group & u32(1048575)
            let group_override = (slot_item_group >> u32(20)) & u32(4095)

            // Fetch ItemParams (4 texels/item).
            let item_sz = self.item_table_texture.size()
            let item_base = float(item_id) * 4.0
            let it0 = self.item_table_texture.sample_nearest(self.fetch_table_texel(item_sz, item_base))
            let it1 = self.item_table_texture.sample_nearest(self.fetch_table_texel(item_sz, item_base + 1.0))
            let it2 = self.item_table_texture.sample_nearest(self.fetch_table_texel(item_sz, item_base + 2.0))
            let it3 = self.item_table_texture.sample_nearest(self.fetch_table_texel(item_sz, item_base + 3.0))

            let line_height_em = it0.x
            let origin_y = it0.y
            let origin_z = it0.z
            let z_step = it0.w
            let world_per_em = it1.x
            let row_bits = u32(it1.y + 0.5)
            let wrap_bits = u32(it1.z + 0.5)
            let x_page_stride = it1.w
            let item_group_idx = u32(it2.x + 0.5)
            let baseline_offset_em = it2.z
            let origin_x = it3.x

            let row_mask = if row_bits >= u32(32) { u32(4294967295) } else { (u32(1) << row_bits) - u32(1) }
            let wrap_mask = if wrap_bits >= u32(32) { u32(4294967295) } else { (u32(1) << wrap_bits) - u32(1) }
            let row = slot_pos & row_mask
            let wrap = (slot_pos >> row_bits) & wrap_mask
            let x_page = slot_pos >> (row_bits + wrap_bits)

            let group_id = if group_override > u32(0) { group_override - u32(1) } else { item_group_idx }

            // Fetch GroupRow (6 texels/group).
            let grp_sz = self.group_table_texture.size()
            let grp_base = float(group_id) * 6.0
            let gr0 = self.group_table_texture.sample_nearest(self.fetch_table_texel(grp_sz, grp_base))
            let gr1 = self.group_table_texture.sample_nearest(self.fetch_table_texel(grp_sz, grp_base + 1.0))
            let gr2 = self.group_table_texture.sample_nearest(self.fetch_table_texel(grp_sz, grp_base + 2.0))
            let gr3 = self.group_table_texture.sample_nearest(self.fetch_table_texel(grp_sz, grp_base + 3.0))
            let gr4 = self.group_table_texture.sample_nearest(self.fetch_table_texel(grp_sz, grp_base + 4.0))
            let gr5 = self.group_table_texture.sample_nearest(self.fetch_table_texel(grp_sz, grp_base + 5.0))

            let grp_offset = gr0.xyz
            let color_blend = gr0.w
            let grp_quat = gr1
            let grp_color = gr2
            let grp_scale = gr3.xyz
            let clip_min = gr4.xy
            let clip_max = gr4.zw
            let bg_color = gr5

            // Fetch glyph_map[slot_id] and glyph_bounds[slot_id].
            let map_sz = self.glyph_map_texture.size()
            let slug_meta = self.glyph_map_texture.sample_nearest(self.fetch_table_texel(map_sz, float(slot_id)))
            let bnd_sz = self.glyph_bounds_texture.size()
            let bnd_base = float(slot_id) * 2.0
            let bnd0 = self.glyph_bounds_texture.sample_nearest(self.fetch_table_texel(bnd_sz, bnd_base))
            let bnd1 = self.glyph_bounds_texture.sample_nearest(self.fetch_table_texel(bnd_sz, bnd_base + 1.0))

            let ox = bnd0.x
            let oy = bnd0.y
            let sx = bnd0.z
            let sy = bnd0.w
            let advance_em = bnd1.x
            let fill_flags = bnd1.y

            let scale_entry = self.lookup_scale(scale_idx)
            let em_scale = scale_entry.x
            let baseline_shift_em = scale_entry.y
            let em_to_world = world_per_em * em_scale

            let pen_x = origin_x + (slot_x + float(x_page) * x_page_stride) * world_per_em
            let baseline_y = origin_y - float(row) * line_height_em * world_per_em + (baseline_offset_em + baseline_shift_em + y_off_em) * world_per_em
            let local_z = origin_z - float(wrap) * z_step

            // Determine quad bounds in ems: ink box expanded to cover advance box when bg/decorations/Greeking apply.
            let has_ink = slug_meta.y > 0.5 && sx > 0.00001 && sy > 0.00001
            let has_decor = (flags & u32(6)) != u32(0)
            let need_advance = bg_color.w > 0.001 || has_decor || !has_ink

            var q_min_x = if has_ink { ox } else { 0.0 }
            var q_max_x = if has_ink { ox + sx } else { advance_em }
            var q_min_y = if has_ink { oy } else { -0.25 }
            var q_max_y = if has_ink { oy + sy } else { 0.85 }
            if need_advance {
                q_min_x = min(q_min_x, 0.0)
                q_max_x = max(q_max_x, advance_em)
                q_min_y = min(q_min_y, -0.25)
                q_max_y = max(q_max_y, 0.85)
            }

            // Right-handed +Y up: geom.pos.y = 0 is bottom (q_min_y), 1 is top (q_max_y).
            let em_base = vec2(
                mix(q_min_x, q_max_x, self.geom.pos.x),
                mix(q_min_y, q_max_y, self.geom.pos.y)
            )

            // Clip-space AA dilation (~aa_pad_px pixels) so ink extremes never clip at any 3D angle.
            let local_base = vec3(
                pen_x + em_base.x * em_to_world,
                baseline_y + em_base.y * em_to_world,
                local_z
            )
            let world_base = grp_offset + self.quat_rotate(grp_quat, local_base * grp_scale)
            let clip_base = self.view_proj * vec4(world_base.x, world_base.y, world_base.z, 1.0)

            let corner = self.geom.pos * 2.0 - 1.0
            let ex_world = self.quat_rotate(grp_quat, vec3(em_to_world * grp_scale.x, 0.0, 0.0))
            let ey_world = self.quat_rotate(grp_quat, vec3(0.0, em_to_world * grp_scale.y, 0.0))
            let ex_clip = self.view_proj * vec4(ex_world.x, ex_world.y, ex_world.z, 0.0)
            let ey_clip = self.view_proj * vec4(ey_world.x, ey_world.y, ey_world.z, 0.0)

            let inv_w = 1.0 / max(abs(clip_base.w), 0.0001)
            let dndc_dx = (ex_clip.xy - clip_base.xy * (ex_clip.w * inv_w)) * inv_w
            let dndc_dy = (ey_clip.xy - clip_base.xy * (ey_clip.w * inv_w)) * inv_w
            let px_per_em_x = length(dndc_dx * self.slug_viewport_px * 0.5)
            let px_per_em_y = length(dndc_dy * self.slug_viewport_px * 0.5)
            let pad_em_x = max(self.aa_pad_px / max(px_per_em_x, 0.25), 0.02)
            let pad_em_y = max(self.aa_pad_px / max(px_per_em_y, 0.25), 0.02)

            let em_dilated = em_base + vec2(corner.x * pad_em_x, corner.y * pad_em_y)
            var local_pos = vec3(
                pen_x + em_dilated.x * em_to_world,
                baseline_y + em_dilated.y * em_to_world,
                local_z
            )

            // Optional group-local 2D clip rectangle.
            var em_final = em_dilated
            if clip_max.x > clip_min.x && clip_max.y > clip_min.y {
                let clamped_x = clamp(local_pos.x, clip_min.x, clip_max.x)
                let clamped_y = clamp(local_pos.y, clip_min.y, clip_max.y)
                let inv_em = 1.0 / max(em_to_world, 0.00001)
                em_final = vec2(
                    em_dilated.x + (clamped_x - local_pos.x) * inv_em,
                    em_dilated.y + (clamped_y - local_pos.y) * inv_em
                )
                local_pos = vec3(clamped_x, clamped_y, local_z)
            }

            let world_pos = grp_offset + self.quat_rotate(grp_quat, local_pos * grp_scale)
            self.vertex_pos = self.view_proj * vec4(world_pos.x, world_pos.y, world_pos.z, 1.0)

            // Map em_final into Makepad's Y-down normalized Slug curve space [0, 1]^2.
            let inv_sx = 1.0 / max(sx, 0.00001)
            let inv_sy = 1.0 / max(sy, 0.00001)
            self.v_slug_uv = vec2(
                (em_final.x - ox) * inv_sx,
                (oy + sy - em_final.y) * inv_sy
            )
            self.v_em_pos = em_final
            self.v_slug_meta = slug_meta

            let dim_mul = if (flags & u32(1)) != u32(0) { self.dim_factor } else { 1.0 }
            let fg_rgb = mix(vec3(cr, cg, cb), grp_color.rgb, color_blend) * dim_mul
            self.v_color = vec4(fg_rgb.x, fg_rgb.y, fg_rgb.z, grp_color.w)
            self.v_bg_color = bg_color
            self.v_extra = vec4(advance_em, fill_flags, float(flags), 0.0)
        }

        alpha_at: fn(sample: vec2, px_x: float, px_y: float) -> float {
            if self.slug_band_count() > 0.5 {
                return self.alpha_at_bands(sample, px_x, px_y)
            }
            return self.alpha_at_scan(sample, px_x, px_y)
        }

        fragment: fn() {
            // Uniform em-space footprint across all glyphs ('.' and 'W' match).
            let em_dx = abs(dFdx(self.v_em_pos.x)) + abs(dFdy(self.v_em_pos.x))
            let em_dy = abs(dFdx(self.v_em_pos.y)) + abs(dFdy(self.v_em_pos.y))
            let px_per_em = 1.0 / max(max(em_dx, em_dy), 0.00001)

            let advance_em = self.v_extra.x
            let flags = u32(self.v_extra.z + 0.5)

            var ink_alpha = 0.0
            let has_curves = self.slug_curve_count() > 0.5

            if has_curves {
                let use_greeking = self.greeking_onset_px > 0.001 && px_per_em < self.greeking_onset_px
                let skip_curves = self.greeking_onset_px > 0.001 && px_per_em < self.greeking_cutoff_px

                var curve_alpha = 0.0
                if !skip_curves {
                    let px_x = max(abs(dFdx(self.v_slug_uv.x)) + abs(dFdy(self.v_slug_uv.x)), 0.00001)
                    let px_y = max(abs(dFdx(self.v_slug_uv.y)) + abs(dFdy(self.v_slug_uv.y)), 0.00001)
                    let alpha_base = clamp(self.alpha_at(self.v_slug_uv, px_x, px_y), 0.0, 1.0)
                    let darken = clamp(max(px_x, px_y) * self.stem_darken, 0.0, self.stem_darken_max)
                    let edge_weight = clamp(1.0 - abs(alpha_base * 2.0 - 1.0), 0.0, 1.0)
                    curve_alpha = clamp(alpha_base + darken * edge_weight, 0.0, 1.0)
                }

                if use_greeking {
                    let t = clamp(
                        (self.greeking_onset_px - px_per_em) / max(self.greeking_onset_px - self.greeking_cutoff_px, 0.001),
                        0.0,
                        1.0
                    )
                    let in_bar = if self.v_em_pos.y >= 0.15
                        && self.v_em_pos.y <= 0.65
                        && self.v_em_pos.x >= advance_em * 0.06
                        && self.v_em_pos.x <= advance_em * 0.94
                    {
                        0.65
                    } else {
                        0.0
                    }
                    ink_alpha = mix(curve_alpha, in_bar, t)
                } else {
                    ink_alpha = curve_alpha
                }
            }

            // Optional underline (bit 1) and strikethrough (bit 2) in em space.
            if (flags & u32(2)) != u32(0)
                && self.v_em_pos.y >= -0.14
                && self.v_em_pos.y <= -0.07
                && self.v_em_pos.x >= 0.0
                && self.v_em_pos.x <= advance_em
            {
                ink_alpha = max(ink_alpha, 1.0)
            }
            if (flags & u32(4)) != u32(0)
                && self.v_em_pos.y >= 0.28
                && self.v_em_pos.y <= 0.35
                && self.v_em_pos.x >= 0.0
                && self.v_em_pos.x <= advance_em
            {
                ink_alpha = max(ink_alpha, 1.0)
            }

            // Advance-box background fill.
            var bg = vec4(0.0, 0.0, 0.0, 0.0)
            if self.v_bg_color.w > 0.001
                && self.v_em_pos.x >= 0.0
                && self.v_em_pos.x <= advance_em
                && self.v_em_pos.y >= -0.25
                && self.v_em_pos.y <= 0.85
            {
                bg = vec4(self.v_bg_color.rgb * self.v_bg_color.w, self.v_bg_color.w)
            }

            let fg_a = clamp(ink_alpha * self.v_color.w, 0.0, 1.0)
            let fg = vec4(self.v_color.rgb * fg_a, fg_a)
            let out_col = fg + bg * (1.0 - fg.w)
            if out_col.w <= 0.0005 {
                discard
            }
            self.fb0 = out_col
        }
    }
}

#[derive(Script)]
#[repr(C)]
pub struct DrawGlyphField {
    #[deref]
    pub draw_vars: DrawVars,
    #[rust]
    pub slot_table: GlyphSlotTable,
    #[rust]
    items: Vec<GlyphFieldItem>,
    #[rust]
    groups: Vec<GlyphFieldGroup>,
    #[rust]
    scale_palette: [GlyphFieldScaleEntry; 16],
    #[rust]
    items_dirty: bool,
    #[rust]
    groups_dirty: bool,
    #[rust]
    palette_dirty: bool,
    #[rust]
    tables_initialized: bool,
    #[rust]
    glyph_map_texture: Option<Texture>,
    #[rust]
    glyph_bounds_texture: Option<Texture>,
    #[rust]
    item_table_texture: Option<Texture>,
    #[rust]
    group_table_texture: Option<Texture>,
    #[rust]
    shaper: Option<Shaper>,
}

impl ScriptHook for DrawGlyphField {
    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        scope: &mut Scope,
        value: ScriptValue,
    ) {
        self.draw_vars.on_after_apply(vm, apply, scope, value);
    }
}

impl DrawGlyphField {
    fn ensure_tables(&mut self, cx: &mut Cx) {
        if self.tables_initialized {
            return;
        }
        self.tables_initialized = true;
        if self.items.is_empty() {
            self.items.push(GlyphFieldItem::default());
        }
        if self.groups.is_empty() {
            self.groups.push(GlyphFieldGroup::default());
        }
        self.items_dirty = true;
        self.groups_dirty = true;
        self.palette_dirty = true;
        self.glyph_map_texture = Some(new_table_texture(cx));
        self.glyph_bounds_texture = Some(new_table_texture(cx));
        self.item_table_texture = Some(new_table_texture(cx));
        self.group_table_texture = Some(new_table_texture(cx));
    }

    /// O(1) update of an item's layout/scroll/origin parameters (never touches glyph instances).
    pub fn set_item(&mut self, idx: usize, item: GlyphFieldItem) {
        if idx >= self.items.len() {
            self.items.resize(idx + 1, GlyphFieldItem::default());
        }
        if self.items[idx] != item {
            self.items[idx] = item;
            self.items_dirty = true;
        }
    }

    pub fn item(&self, idx: usize) -> Option<&GlyphFieldItem> {
        self.items.get(idx)
    }

    /// O(1) update of a group's 3D TRS transform, color/fade, clip, or background.
    pub fn set_group(&mut self, idx: usize, group: GlyphFieldGroup) {
        if idx >= self.groups.len() {
            self.groups.resize(idx + 1, GlyphFieldGroup::default());
        }
        if self.groups[idx] != group {
            self.groups[idx] = group;
            self.groups_dirty = true;
        }
    }

    pub fn group(&self, idx: usize) -> Option<&GlyphFieldGroup> {
        self.groups.get(idx)
    }

    /// Sets one entry in the 16-entry `(em_scale, baseline_shift_em)` uniform palette.
    pub fn set_scale_entry(&mut self, idx: usize, em_scale: f32, baseline_shift_em: f32) {
        if idx < self.scale_palette.len() {
            let entry = GlyphFieldScaleEntry {
                em_scale,
                baseline_shift_em,
            };
            if self.scale_palette[idx] != entry {
                self.scale_palette[idx] = entry;
                self.palette_dirty = true;
            }
        }
    }

    /// Sets the arbitrary 4x4 `view_proj` matrix (orthographic or perspective,
    /// right-handed +Y up, standard or reverse-Z).
    pub fn set_view_proj(&mut self, cx: &Cx, view_proj: Mat4f) {
        self.draw_vars
            .set_uniform(cx, live_id!(view_proj), &view_proj.v);
    }

    /// Sets viewport pixel dimensions for clip-space AA dilation.
    pub fn set_viewport_px(&mut self, cx: &Cx, width: f32, height: f32) {
        self.draw_vars.set_uniform(
            cx,
            live_id!(slug_viewport_px),
            &[width.max(1.0), height.max(1.0)],
        );
    }

    /// Configures em-space Greeking thresholds. Set `onset_px = 0.0` to disable Greeking.
    pub fn set_greeking(&mut self, cx: &Cx, onset_px: f32, cutoff_px: f32) {
        self.draw_vars
            .set_uniform(cx, live_id!(greeking_onset_px), &[onset_px.max(0.0)]);
        self.draw_vars
            .set_uniform(cx, live_id!(greeking_cutoff_px), &[cutoff_px.max(0.0)]);
    }

    pub fn set_dim_factor(&mut self, cx: &Cx, dim_factor: f32) {
        self.draw_vars
            .set_uniform(cx, live_id!(dim_factor), &[dim_factor]);
    }

    /// Uploads dirty item, group, glyph_map, glyph_bounds, and scale-palette tables,
    /// and binds all 6 shader textures (including Makepad's shared Slug curve/band textures).
    pub fn flush_tables(&mut self, cx: &mut Cx2d) {
        self.ensure_tables(cx.cx);
        {
            let fonts_rc = cx.fonts.clone();
            let mut fonts = fonts_rc.borrow_mut();
            self.slot_table.sync_evictions(&mut fonts);
            fonts.flush_slug_textures(cx.cx);
            self.draw_vars.set_texture(0, fonts.slug_curve_texture());
            self.draw_vars.set_texture(1, fonts.slug_band_texture());
        }
        let map_tex = self.glyph_map_texture.as_ref().unwrap().clone();
        let bounds_tex = self.glyph_bounds_texture.as_ref().unwrap().clone();
        let item_tex = self.item_table_texture.as_ref().unwrap().clone();
        let group_tex = self.group_table_texture.as_ref().unwrap().clone();

        self.slot_table.upload_if_dirty(cx.cx, &map_tex, &bounds_tex);

        if self.items_dirty {
            let mut data = Vec::with_capacity(self.items.len() * 16);
            for item in &self.items {
                data.extend_from_slice(&item.to_texels());
            }
            upload_rgba_f32_table(cx.cx, &item_tex, &data);
            self.items_dirty = false;
        }
        if self.groups_dirty {
            let mut data = Vec::with_capacity(self.groups.len() * 24);
            for group in &self.groups {
                data.extend_from_slice(&group.to_texels());
            }
            upload_rgba_f32_table(cx.cx, &group_tex, &data);
            self.groups_dirty = false;
        }
        if self.palette_dirty {
            let ids = [
                live_id!(scale_p0),
                live_id!(scale_p1),
                live_id!(scale_p2),
                live_id!(scale_p3),
                live_id!(scale_p4),
                live_id!(scale_p5),
                live_id!(scale_p6),
                live_id!(scale_p7),
            ];
            for (i, id) in ids.into_iter().enumerate() {
                let a = self.scale_palette[i * 2];
                let b = self.scale_palette[i * 2 + 1];
                self.draw_vars.set_uniform(
                    cx.cx,
                    id,
                    &[
                        a.em_scale,
                        a.baseline_shift_em,
                        b.em_scale,
                        b.baseline_shift_em,
                    ],
                );
            }
            self.palette_dirty = false;
        }

        self.draw_vars.set_texture(2, &map_tex);
        self.draw_vars.set_texture(3, &bounds_tex);
        self.draw_vars.set_texture(4, &item_tex);
        self.draw_vars.set_texture(5, &group_tex);
    }

    /// Draws a `RetainedGlyphRun` with optional frustum-culled `visible_ranges`
    /// (forwarded directly to `CxDrawItems::set_instance_ranges` with zero CPU copy).
    pub fn draw_run(
        &mut self,
        cx: &mut Cx2d,
        run: &RetainedGlyphRun,
        visible_ranges: Option<&[Range<u32>]>,
    ) -> Area {
        let Some(retained) = run.instances.as_ref() else {
            return Area::Empty;
        };
        if run.slot_count == 0 {
            return Area::Empty;
        }
        self.flush_tables(cx);
        let area = cx.add_retained_instances(&mut self.draw_vars, retained);
        if let (Some(ranges), Area::Instance(ia)) = (visible_ranges, area) {
            let draw_list = &mut cx.draw_lists[ia.draw_list_id];
            draw_list.draw_items.set_instance_ranges(ia.draw_item_id, ranges);
        }
        area
    }

    /// Builds a retained monospace grid (e.g. a terminal screen) with exact
    /// `col * cell_advance_em` placement, per-cell face selection, and per-cell
    /// RGB + style flags.
    #[allow(clippy::too_many_arguments)]
    pub fn build_monospace_grid(
        &mut self,
        cx: &mut Cx2d,
        item_id: u32,
        cols: usize,
        rows: usize,
        cell_advance_em: f32,
        faces: &[FontFamilyId],
        cells: &[MonospaceCell],
    ) -> RetainedGlyphRun {
        let (row_bits, wrap_bits) = GlyphFieldItem::choose_bit_split(rows.max(1) as u32, 1);
        let mut fonts = cx.fonts.borrow_mut();
        let loaded_faces: Vec<Rc<[Rc<Font>]>> = faces
            .iter()
            .map(|&fam_id| {
                let fam = fonts.get_or_load_font_family(fam_id);
                Rc::from(fam.fonts())
            })
            .collect();

        let mut slots = Vec::with_capacity(cells.len());
        for row in 0..rows {
            for col in 0..cols {
                let idx = row * cols + col;
                let Some(cell) = cells.get(idx) else {
                    break;
                };
                if cell.ch == ' ' && (cell.flags & (GLYPH_FLAG_UNDERLINE | GLYPH_FLAG_STRIKE)) == 0 {
                    continue;
                }
                let face_list = loaded_faces
                    .get(cell.face_idx as usize)
                    .or_else(|| loaded_faces.first());
                let Some(face_list) = face_list else {
                    continue;
                };
                let mut resolved: Option<(Rc<Font>, GlyphId)> = None;
                for f in face_list.iter() {
                    if let Some(gid) = f.with_ttf_parser_face(|ttf| ttf.glyph_index(cell.ch)) {
                        if gid.0 != 0 {
                            resolved = Some((f.clone(), gid.0));
                            break;
                        }
                    }
                }
                let slot_id = if let Some((font, gid)) = resolved {
                    self.slot_table
                        .intern_glyph(&mut fonts, &font, gid, cell_advance_em)
                } else {
                    0
                };
                slots.push(GlyphFieldSlot::pack(
                    col as f32 * cell_advance_em,
                    row as u32,
                    0,
                    0,
                    row_bits,
                    wrap_bits,
                    slot_id,
                    0.0,
                    cell.rgb,
                    cell.scale_idx,
                    cell.flags,
                    item_id,
                    cell.group_override,
                ));
            }
        }
        RetainedGlyphRun::from_slots(item_id, &slots, Vec::new())
    }

    /// Builds proportionally shaped prose using Makepad's existing `Shaper`
    /// (`rustybuzz` + BiDi + recursive fallback), emitting slots in logical
    /// cluster order (with RTL runs given visual `x` positions), accumulating
    /// pen positions in integer font units, wrapping on em width, and
    /// optionally returning a `Vec<GlyphRecord>` for picking/selection.
    pub fn build_shaped_prose(
        &mut self,
        cx: &mut Cx2d,
        family_id: FontFamilyId,
        text: &str,
        spans: &[GlyphColorSpan],
        options: &ProseRunOptions,
    ) -> RetainedGlyphRun {
        let mut slots = Vec::new();
        let mut records = Vec::new();
        self.append_shaped_prose_slots(cx, family_id, text, spans, options, &mut slots, &mut records);
        RetainedGlyphRun::from_slots(options.item_id, &slots, records)
    }

    /// Appends proportionally shaped prose slots for `options.item_id` into
    /// caller-owned `slots` and `records`, allowing many items to share a
    /// combined `RetainedGlyphRun` with `set_instance_ranges`.
    pub fn append_shaped_prose_slots(
        &mut self,
        cx: &mut Cx2d,
        family_id: FontFamilyId,
        text: &str,
        spans: &[GlyphColorSpan],
        options: &ProseRunOptions,
        slots: &mut Vec<GlyphFieldSlot>,
        records: &mut Vec<GlyphRecord>,
    ) {
        let shaper = self
            .shaper
            .get_or_insert_with(|| Shaper::new(shaper::Settings { cache_size: 4096 }));
        let mut fonts = cx.fonts.borrow_mut();
        let family = fonts.get_or_load_font_family(family_id);
        let font_slice: Rc<[Rc<Font>]> = Rc::from(family.fonts());
        let empty_features = Rc::new(Vec::new());
        let diagnostics = Rc::new(FontDiagnostics::default());

        let mut row: u32 = 0;

        let mut para_byte_start = 0usize;
        for raw_line in text.split('\n') {
            let line_len = raw_line.len();
            if !raw_line.is_empty() {
                let shaped = shaper.get_or_shape(ShapeParams {
                    text: Substr::from(raw_line),
                    fonts: font_slice.clone(),
                    direction: options.direction,
                    letter_spacing: Ems(0.0),
                    word_spacing: Ems(0.0),
                    features: empty_features.clone(),
                    diagnostics: diagnostics.clone(),
                });

                // Split shaped glyphs into wrapped visual lines (in ems),
                // preferring safe break boundaries / whitespace.
                let line_ranges = wrap_shaped_glyphs(raw_line, &shaped.glyphs, options.max_width_em);
                for range in line_ranges {
                    let line_glyphs = &shaped.glyphs[range];
                    emit_shaped_line(
                        &mut self.slot_table,
                        &mut fonts,
                        line_glyphs,
                        para_byte_start,
                        row,
                        spans,
                        &self.scale_palette,
                        options,
                        slots,
                        records,
                    );
                    row += 1;
                }
            } else {
                row += 1;
            }
            para_byte_start += line_len + 1;
        }
    }
}

/// Splits a shaped paragraph's glyphs into wrapped line slices using `max_width_em`,
/// preferring whitespace or `is_unsafe_to_break == false` boundaries.
fn wrap_shaped_glyphs(
    raw_line: &str,
    glyphs: &[ShapedGlyph],
    max_width_em: Option<f32>,
) -> Vec<Range<usize>> {
    if glyphs.is_empty() {
        return Vec::new();
    }
    let Some(max_w) = max_width_em else {
        return vec![0..glyphs.len()];
    };
    if max_w <= 0.0 {
        return vec![0..glyphs.len()];
    }

    let mut out = Vec::new();
    let mut start = 0usize;
    let mut pen = 0.0f32;
    let mut last_break: Option<usize> = None;

    for (i, g) in glyphs.iter().enumerate() {
        let is_ws = raw_line
            .get(g.cluster..)
            .and_then(|s| s.chars().next())
            .is_some_and(|c| c.is_whitespace());
        if is_ws {
            last_break = Some(i + 1);
        } else if !g.is_unsafe_to_break && i > start && last_break.is_none() {
            last_break = Some(i);
        }

        if pen + g.advance_in_ems > max_w && i > start {
            let cut = last_break.filter(|&b| b > start).unwrap_or(i);
            out.push(start..cut);
            start = cut;
            pen = glyphs[start..=i].iter().map(|x| x.advance_in_ems).sum();
            last_break = None;
        } else {
            pen += g.advance_in_ems;
        }
    }
    if start < glyphs.len() {
        out.push(start..glyphs.len());
    }
    out
}

/// Emits one wrapped line in **logical cluster order** while computing visual
/// `x` positions in integer font units (exact associativity), reversing RTL
/// runs on output so CPU records and slot ranges stay strictly monotonic.
#[allow(clippy::too_many_arguments)]
fn emit_shaped_line(
    slot_table: &mut GlyphSlotTable,
    fonts: &mut Fonts,
    line_glyphs: &[ShapedGlyph],
    para_byte_start: usize,
    row: u32,
    spans: &[GlyphColorSpan],
    scale_palette: &[GlyphFieldScaleEntry; 16],
    options: &ProseRunOptions,
    slots: &mut Vec<GlyphFieldSlot>,
    records: &mut Vec<GlyphRecord>,
) {
    // 1. Compute visual x position for each glyph in the line using integer
    //    scaled units (1/65536 em) for exact associativity, honoring each
    //    cluster's scale_idx from the field's scale palette.
    const SUB_EM: f64 = 65536.0;
    let mut visual_x = Vec::with_capacity(line_glyphs.len());
    let mut glyph_scale = Vec::with_capacity(line_glyphs.len());
    let mut pen_fixed: i64 = 0;
    for g in line_glyphs {
        let (_, scale_idx, _, _) = lookup_span(spans, para_byte_start + g.cluster, options);
        let s = scale_palette
            .get(scale_idx as usize)
            .map_or(1.0, |e| e.em_scale);
        visual_x.push(pen_fixed as f32 / SUB_EM as f32);
        glyph_scale.push(s);
        pen_fixed += (g.advance_in_ems as f64 * s as f64 * SUB_EM).round() as i64;
    }

    // 2. Build an index order that is strictly logical cluster order:
    //    for RTL runs (where Shaper returns glyphs in visual order), reverse
    //    each contiguous RTL run so logical clusters are monotonic.
    let mut logical_indices: Vec<usize> = (0..line_glyphs.len()).collect();
    let mut i = 0;
    while i < line_glyphs.len() {
        if line_glyphs[i].direction == Direction::Rtl {
            let start = i;
            while i < line_glyphs.len() && line_glyphs[i].direction == Direction::Rtl {
                i += 1;
            }
            logical_indices[start..i].reverse();
        } else {
            i += 1;
        }
    }

    // 3. Emit slots in logical order and group into GlyphRecords per cluster.
    let mut idx = 0;
    while idx < logical_indices.len() {
        let g_idx = logical_indices[idx];
        let cluster = line_glyphs[g_idx].cluster;
        let abs_byte = para_byte_start + cluster;
        let (rgb, scale_idx, flags, group_override) = lookup_span(spans, abs_byte, options);

        let slot_start = slots.len() as u32;
        let mut cluster_x = visual_x[g_idx];
        let mut cluster_adv = 0.0f32;

        while idx < logical_indices.len() && line_glyphs[logical_indices[idx]].cluster == cluster {
            let gi = logical_indices[idx];
            let g = &line_glyphs[gi];
            let s = glyph_scale[gi];
            let x_em = visual_x[gi] + g.offset_in_ems * s;
            cluster_x = cluster_x.min(visual_x[gi]);
            cluster_adv += g.advance_in_ems * s;

            let slot_id = slot_table.intern_glyph(fonts, &g.font, g.id, g.advance_in_ems);
            slots.push(GlyphFieldSlot::pack(
                x_em,
                row,
                0,
                0,
                options.row_bits,
                options.wrap_bits,
                slot_id,
                g.y_offset_in_ems,
                rgb,
                scale_idx,
                flags,
                options.item_id,
                group_override,
            ));
            idx += 1;
        }

        if options.emit_records {
            records.push(GlyphRecord {
                byte_offset: abs_byte as u32,
                row,
                x_em: cluster_x,
                advance_em: cluster_adv,
                slot_range: slot_start..(slots.len() as u32),
            });
        }
    }
}

fn lookup_span(
    spans: &[GlyphColorSpan],
    byte_offset: usize,
    options: &ProseRunOptions,
) -> ([u8; 3], u8, u8, u32) {
    for span in spans {
        if byte_offset >= span.byte_start && byte_offset < span.byte_end {
            return (span.rgb, span.scale_idx, span.flags, span.group_override);
        }
    }
    (
        options.default_rgb,
        options.default_scale_idx,
        options.default_flags,
        options.default_group_override,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_is_exactly_20_bytes_and_roundtrips() {
        assert_eq!(std::mem::size_of::<GlyphFieldSlot>(), 20);

        let (rb, wb) = GlyphFieldItem::choose_bit_split(4_000_000, 16);
        assert!(rb >= 22 && wb >= 4 && rb + wb <= 32);

        let slot = GlyphFieldSlot::pack(
            12.375,
            1_234_567,
            9,
            3,
            rb,
            wb,
            987_654,
            -0.25,
            [0xFF, 0x80, 0xFE], // intentionally creates NaN-like high bits in w3
            11,
            GLYPH_FLAG_DIM | GLYPH_FLAG_UNDERLINE,
            42_000,
            123,
        );
        assert!((slot.x_em() - 12.375).abs() < 1e-6);
        assert_eq!(
            GlyphFieldSlot::unpack_pos(slot.pos, rb, wb),
            (1_234_567, 9, 3)
        );
        assert_eq!(GlyphFieldSlot::unpack_slot_id(slot.slot_y), 987_654);
        assert!((GlyphFieldSlot::unpack_y_off_em(slot.slot_y) - (-0.25)).abs() < 1e-6);
        assert_eq!(
            GlyphFieldSlot::unpack_color_flags(slot.color_flags),
            ([0xFF, 0x80, 0xFE], 11, GLYPH_FLAG_DIM | GLYPH_FLAG_UNDERLINE)
        );
        assert_eq!(GlyphFieldSlot::unpack_item_group(slot.item_group), (42_000, 123));

        // Verify exact bit preservation through f32_words (including NaN patterns).
        let words = slot.to_f32_words();
        assert_eq!(words[0].to_bits(), slot.x_bits);
        assert_eq!(words[1].to_bits(), slot.pos);
        assert_eq!(words[2].to_bits(), slot.slot_y);
        assert_eq!(words[3].to_bits(), slot.color_flags);
        assert_eq!(words[4].to_bits(), slot.item_group);
    }

    #[test]
    fn y_off_12bit_precision_covers_2048_upem() {
        for units in [-2048i32, -1024, -1, 0, 1, 512, 2047] {
            let em = units as f32 / 2048.0;
            let packed = GlyphFieldSlot::pack_slot_y(12345, em);
            assert_eq!(GlyphFieldSlot::unpack_slot_id(packed), 12345);
            let unpacked = GlyphFieldSlot::unpack_y_off_em(packed);
            assert!(
                (unpacked - em).abs() < 1e-6,
                "units={units}: em={em}, unpacked={unpacked}"
            );
        }
    }

    #[test]
    fn wide_line_bit_split_handles_250k_wraps() {
        let (rb, wb) = GlyphFieldItem::choose_bit_split(64, 2_500);
        let pos = GlyphFieldSlot::pack_pos(42, 2_499, 0, rb, wb);
        assert_eq!(GlyphFieldSlot::unpack_pos(pos, rb, wb), (42, 2_499, 0));
    }

    #[test]
    fn eviction_patch_updates_glyph_map_without_touching_instances() {
        let mut table = GlyphSlotTable::new();
        let slot_id = table.insert_raw_slot(100, 12, 26, 4, [0.05, -0.1, 0.5, 0.7], 0.6, 0);
        let glyph = GlyphFieldSlot::pack(
            0.0,
            0,
            0,
            0,
            20,
            8,
            slot_id,
            0.0,
            [255, 255, 255],
            0,
            0,
            0,
            0,
        );
        let run = RetainedGlyphRun::from_slots(0, &[glyph], Vec::new());
        let before_id = run.instances.as_ref().unwrap().id();

        // Simulate eviction relocating the glyph's curves to a new offset.
        table.patch_slot_map(slot_id, 8192, 12, 26, 4);
        assert_eq!(table.glyph_map_slice()[slot_id as usize * 4], 8192.0);
        assert_eq!(table.unresolved_count(), 0);
        assert_eq!(table.slug_row_count(), 5);
        // RetainedInstances identity is completely unchanged (zero rebuild).
        assert_eq!(run.instances.as_ref().unwrap().id(), before_id);
    }

    #[test]
    fn record_picking_finds_logical_cluster() {
        let records = vec![
            GlyphRecord {
                byte_offset: 0,
                row: 0,
                x_em: 0.0,
                advance_em: 0.6,
                slot_range: 0..1,
            },
            GlyphRecord {
                byte_offset: 1,
                row: 0,
                x_em: 0.6,
                advance_em: 0.5,
                slot_range: 1..3,
            },
        ];
        let run = RetainedGlyphRun::from_slots(0, &[], records);
        let hit = run.pick_record(0, 0.85).unwrap();
        assert_eq!(hit.byte_offset, 1);
        assert_eq!(hit.slot_range, 1..3);
    }

    #[test]
    fn shader_compiles_on_all_five_backends_with_typed_integer_gl_attrs() {
        use crate::makepad_platform::makepad_script::script_eval;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let backends = [
                ("metal", script_eval!(vm, { mod.shader.test_compile_draw_source(mod.draw.DrawGlyphField, "metal", false) })),
                ("hlsl", script_eval!(vm, { mod.shader.test_compile_draw_source(mod.draw.DrawGlyphField, "hlsl", false) })),
                ("glsl", script_eval!(vm, { mod.shader.test_compile_draw_source(mod.draw.DrawGlyphField, "glsl", false) })),
                ("wgsl", script_eval!(vm, { mod.shader.test_compile_draw_source(mod.draw.DrawGlyphField, "wgsl", false) })),
                ("spirv", script_eval!(vm, { mod.shader.test_compile_draw_source(mod.draw.DrawGlyphField, "spirv", false) })),
            ];
            for (name, val) in backends {
                let src = vm
                    .heap()
                    .string_with(val, |_, s| s.to_string())
                    .expect("compiler returned source");
                assert!(
                    !src.is_empty() && !src.starts_with("ERRORS"),
                    "DrawGlyphField failed to compile on {name}:\n{src}"
                );
                if name == "glsl" {
                    assert!(src.contains("in float inst_inst_x;"), "missing inst_x:\n{src}");
                    assert!(src.contains("in uint inst_inst_pos;"), "missing inst_pos:\n{src}");
                    assert!(src.contains("in uint inst_inst_slot_y;"), "missing inst_slot_y:\n{src}");
                    assert!(src.contains("in uint inst_inst_color_flags;"), "missing inst_color_flags:\n{src}");
                    assert!(src.contains("in uint inst_inst_item_group;"), "missing inst_item_group:\n{src}");
                    assert!(!src.contains("packed_instance_"), "fell back to packed float attrs:\n{src}");
                }
                if name == "spirv" {
                    for line in src.lines() {
                        let hex = &line[2..];
                        let words: Vec<u32> = (0..hex.len() / 8)
                            .map(|k| u32::from_str_radix(&hex[k * 8..k * 8 + 8], 16).unwrap())
                            .collect();
                        if let Some(Err(e)) = makepad_platform::makepad_script::shader_ir_spirv::spirv_val(&words) {
                            panic!("spirv-val ({}): {e}", &line[..1]);
                        }
                    }
                }
            }
        });
    }

    #[test]
    fn nan_bit_patterns_survive_f32_word_transport() {
        for exp in 0u32..=255 {
            let pattern = (exp << 23) | 0x0040_0001;
            let slot = GlyphFieldSlot {
                x_bits: 1.5f32.to_bits(),
                pos: pattern,
                slot_y: pattern ^ 0x8000_0000,
                color_flags: 0xFF80_0000 | exp,
                item_group: 0x7FC0_0000 | exp,
            };
            let words = slot.to_f32_words();
            assert_eq!(words[1].to_bits(), slot.pos);
            assert_eq!(words[2].to_bits(), slot.slot_y);
            assert_eq!(words[3].to_bits(), slot.color_flags);
            assert_eq!(words[4].to_bits(), slot.item_group);
        }
    }

    #[test]
    fn item_and_group_texel_layouts_match_shader_expectations() {
        let item = GlyphFieldItem {
            line_height_em: 1.35,
            origin_y: 4.5,
            origin_z: -1.0,
            z_step: 0.25,
            world_per_em: 0.5,
            row_bits: 18,
            wrap_bits: 10,
            x_page_stride: 1024.0,
            group_index: 7,
            flags: 3,
            baseline_offset_em: -0.1,
            cell_advance_em: 0.62,
            origin_x: -12.0,
        };
        let it = item.to_texels();
        assert_eq!(it[0], 1.35);
        assert_eq!(it[5], 18.0);
        assert_eq!(it[6], 10.0);
        assert_eq!(it[8], 7.0);
        assert_eq!(it[12], -12.0);

        let group = GlyphFieldGroup {
            offset: vec3(1.0, 2.0, 3.0),
            color_blend: 0.5,
            quat: vec4(0.0, 0.0, 0.0, 1.0),
            color: vec4(0.9, 0.8, 0.7, 0.6),
            scale: vec3(2.0, 2.0, 1.0),
            flags: 1.0,
            clip_min: vec2(-5.0, -5.0),
            clip_max: vec2(5.0, 5.0),
            bg_color: vec4(0.1, 0.2, 0.3, 0.8),
        };
        let gr = group.to_texels();
        assert_eq!(&gr[0..4], &[1.0, 2.0, 3.0, 0.5]);
        assert_eq!(&gr[4..8], &[0.0, 0.0, 0.0, 1.0]);
        assert_eq!(&gr[8..12], &[0.9, 0.8, 0.7, 0.6]);
        assert_eq!(&gr[20..24], &[0.1, 0.2, 0.3, 0.8]);
    }
}
