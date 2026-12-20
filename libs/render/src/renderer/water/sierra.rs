//! Sierra water's GPU side: a river's flow field as a float texture, the
//! wakes and splashes regrouped per volume into one small float texture,
//! the wind-ripple bands and the foam atlas, and the per-volume uniforms of
//! DrawSceneWater's Sierra mode.
//!
//! Adapted from Sierra Water by Rehan, MIT License — https://patch.gg/rehan/sierra-water
//!
//! Per frame: uniforms only. The field uploads once per solved field, the
//! maps once per look, and the packets (at most PULSE_CAP rows of three
//! texels) whenever the ring changes, into the same buffer.

use super::*;
use makepad_scene::water::{sierra_foam_atlas, sierra_ripple_map, WaterPulses, SIERRA_ATLAS_N, SIERRA_MAP_N, STAND_MAX};
use makepad_scene::PULSE_CAP;

/// Texels per packet row of the pulse texture.
pub const PULSE_TEXELS: usize = 3;

/// The uniforms of one volume's Sierra mode (all zero-effect for plain
/// water: `ctl.x = 0` turns the mode off).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SierraUniforms {
    /// (on, has a flow field, polarising filter, discharge / design).
    pub ctl: [f32; 4],
    /// (clarity, wind, foam, caustics).
    pub look: [f32; 4],
    /// (field corner x, z, cell metres, 0).
    pub grid: [f32; 4],
    /// (nx, nz, 0, 0).
    pub size: [f32; 4],
    /// (first packet row, packet count, 0, 0).
    pub pulse: [f32; 4],
    /// Current (x, z), volume floor y, unused.
    pub current: [f32; 4],
}

/// One volume's Sierra uniforms; `range` is its packets' rows.
pub fn sierra_uniforms(volume: &WaterSurface, range: [u32; 2]) -> SierraUniforms {
    let Some(sierra) = volume.sierra.as_ref() else {
        return SierraUniforms {
            ctl: [0.0, 0.0, 0.0, 1.0],
            look: [1.0, 1.0, 1.0, 1.0],
            grid: [0.0, 0.0, 1.0, 0.0],
            size: [2.0, 2.0, 0.0, 0.0],
            pulse: [0.0; 4],
            current: [0.0; 4],
        };
    };
    let look = sierra.look.clamped();
    let (field, scale, grid, size) = match sierra.field.as_deref() {
        Some(f) => (
            1.0,
            if f.design_flow > 1.0e-6 { look.flow / f.design_flow } else { 0.0 },
            [f.origin[0], f.origin[1], f.cell, 0.0],
            [f.nx as f32, f.nz as f32, 0.0, 0.0],
        ),
        None => (0.0, 1.0, [0.0, 0.0, 1.0, 0.0], [2.0, 2.0, 0.0, 0.0]),
    };
    SierraUniforms {
        ctl: [1.0, field, if look.polar { 1.0 } else { 0.0 }, scale],
        look: [look.clarity, look.wind, look.foam, look.caustics],
        grid,
        size,
        pulse: [range[0] as f32, range[1] as f32, 0.0, 0.0],
        current: [volume.current.x, volume.current.z, volume.min.y, 0.0],
    }
}

/// Regroup the live packets by volume into `out` (PULSE_CAP rows of
/// PULSE_TEXELS RGBA texels, emptied rows zero) and record each volume's
/// (first row, count) in `ranges`. Slot order within a volume: the same
/// order the sim sums them in.
pub fn pack_pulses(pulses: &WaterPulses, volumes: usize, out: &mut [f32], ranges: &mut Vec<[u32; 2]>) {
    ranges.clear();
    ranges.resize(volumes, [0, 0]);
    out.fill(0.0);
    // Stable counting sort. A river can have many stretch volumes even
    // though its packets all belong to a single sheet.
    let packets = || pulses.items.iter().filter(|p| p.amp > 0.0 && (p.volume as usize) < volumes);
    for p in packets() {
        ranges[p.volume as usize][1] += 1;
    }
    let mut row = 0;
    for range in ranges.iter_mut() {
        let count = range[1];
        *range = [row, 0];
        row += count;
    }
    for p in packets() {
        let [first, count] = &mut ranges[p.volume as usize];
        let at = (*first + *count) as usize * PULSE_TEXELS * 4;
        out[at..at + PULSE_TEXELS * 4].copy_from_slice(&p.texels());
        *count += 1;
    }
}

#[derive(Default)]
pub(in crate::renderer) struct SierraGpu {
    /// Flow fields by the field's Arc: texture, world rect and the wet
    /// cells' stage range (the surface's cull bounds).
    fields: Vec<(std::sync::Weak<makepad_scene::FlowField>, Texture, [f32; 4], [f32; 2])>,
    /// Wakes and splashes, RGBA32F, PULSE_TEXELS × PULSE_CAP.
    pulses: Option<Texture>,
    pulses_key: Option<(u64, u64, usize)>,
    /// Per volume: (first packet row, count).
    ranges: Vec<[u32; 2]>,
    /// Wind-ripple bands per (seed, wind direction).
    ripples: Vec<(u64, Texture)>,
    atlas: Option<Texture>,
    blank: Option<Texture>,
}

fn field_key(volume: &WaterSurface) -> Option<*const makepad_scene::FlowField> {
    volume.sierra.as_ref()?.field.as_ref().map(Arc::as_ptr)
}

fn map_key(look: &SeaLook) -> u64 {
    let mut h = look.seed as u64;
    for v in [look.wind_dir[0], look.wind_dir[1]] {
        h = h.wrapping_mul(0x100_0000_01b3) ^ v.to_bits() as u64;
    }
    h
}

fn rgba_f32(cx: &mut Cx, width: usize, height: usize, data: Vec<f32>) -> Texture {
    Texture::new_with_format(cx, TextureFormat::VecRGBAf32 { width, height, data: Some(data), updated: TextureUpdated::Full })
}

fn bgra(cx: &mut Cx, n: usize, data: Vec<u32>) -> Texture {
    Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 { width: n, height: n, data: Some(data), updated: TextureUpdated::Full })
}

impl SierraGpu {
    pub(in crate::renderer) fn enter_realm(&mut self) {
        self.fields.clear();
        self.pulses_key = None;
    }

    /// Make what this frame's Sierra volumes need; re-pack the packets when
    /// the ring (or the volume list) changed.
    pub(in crate::renderer) fn prepare(&mut self, cx: &mut Cx, water: &WaterView, pulses: &WaterPulses) {
        if !water.volumes.iter().any(|v| v.draw_sheet && v.sierra.is_some()) {
            return;
        }
        if self.blank.is_none() {
            self.blank = Some(rgba_f32(cx, 1, 1, vec![0.0; 4]));
        }
        if self.atlas.is_none() {
            self.atlas = Some(bgra(cx, SIERRA_ATLAS_N, sierra_foam_atlas(0x51e7)));
        }
        // A Weak keeps the allocation identity distinct across scene
        // replacements without keeping the old field data alive.
        self.fields.retain(|(k, ..)| water.volumes.iter().any(|v| v.draw_sheet && field_key(v) == Some(k.as_ptr())));
        for v in water.volumes.iter().filter(|v| v.draw_sheet) {
            let Some(sierra) = v.sierra.as_ref() else { continue };
            if let Some(field) = sierra.field.as_ref() {
                if !self.fields.iter().any(|(k, ..)| k.as_ptr() == Arc::as_ptr(field)) {
                    let mut texels = Vec::new();
                    field.texels_into(&mut texels);
                    let tex = rgba_f32(cx, field.nx, field.nz * 2, texels);
                    let (lo, hi) = field.stage_range().unwrap_or((0.0, 0.0));
                    log!("water: sierra field {}x{} cells of {:.2} m, design flow {:.0} m3/s", field.nx, field.nz, field.cell, field.design_flow);
                    self.fields.push((Arc::downgrade(field), tex, field.rect(), [lo, hi]));
                }
            }
            let key = map_key(&v.look);
            if !self.ripples.iter().any(|(k, _)| *k == key) {
                self.ripples.push((key, bgra(cx, SIERRA_MAP_N, sierra_ripple_map(v.look.seed, v.look.wind_dir))));
            }
        }
        let key = (pulses.rev, water.rev, water as *const WaterView as usize);
        if self.pulses_key != Some(key) {
            let tex = self.pulses.get_or_insert_with(|| rgba_f32(cx, PULSE_TEXELS, PULSE_CAP, vec![0.0; PULSE_TEXELS * PULSE_CAP * 4]));
            let mut data = tex.take_vec_f32(cx);
            pack_pulses(pulses, water.volumes.len(), &mut data, &mut self.ranges);
            tex.put_back_vec_f32(cx, data, None);
            self.pulses_key = Some(key);
        }
    }

    /// A field-drawn volume's surface bounds: the field's rect (min x, min
    /// z, max x, max z) and its stage range. Its box is only its first
    /// stretch's.
    pub(in crate::renderer) fn bounds(&self, volume: &WaterSurface) -> Option<([f32; 4], [f32; 2])> {
        let key = field_key(volume)?;
        self.fields.iter().find(|(k, ..)| k.as_ptr() == key).map(|(_, _, rect, stage)| (*rect, *stage))
    }

    pub(in crate::renderer) fn field(&self, volume: &WaterSurface) -> Option<&Texture> {
        let key = field_key(volume)?;
        self.fields.iter().find(|(k, ..)| k.as_ptr() == key).map(|(_, tex, ..)| tex)
    }

    /// Live packets' amplitude bound in volume `index` (cull headroom).
    pub(in crate::renderer) fn headroom(pulses: &WaterPulses, index: usize, volume: &WaterSurface) -> f32 {
        match volume.sierra.as_ref() {
            Some(s) => pulses.amp_sum(index as u32) + if s.field.is_some() { STAND_MAX } else { 0.0 },
            None => 0.0,
        }
    }

    /// Bind volume `index`'s Sierra textures and uniforms (the mode off for
    /// plain water).
    pub(in crate::renderer) fn bind(&self, cx: &Cx, dv: &mut DrawVars, index: usize, volume: &WaterSurface, fallback: &Texture) {
        let range = self.ranges.get(index).copied().unwrap_or([0, 0]);
        let u = sierra_uniforms(volume, if volume.sierra.is_some() { range } else { [0, 0] });
        dv.set_uniform(cx, live_id!(sierra_ctl), &u.ctl);
        dv.set_uniform(cx, live_id!(sierra_look), &u.look);
        dv.set_uniform(cx, live_id!(sierra_grid), &u.grid);
        dv.set_uniform(cx, live_id!(sierra_size), &u.size);
        dv.set_uniform(cx, live_id!(sierra_pulse), &u.pulse);
        dv.set_uniform(cx, live_id!(sierra_current), &u.current);
        let blank = self.blank.as_ref().unwrap_or(fallback);
        let field = self.field(volume).unwrap_or(blank);
        crate::fast_gi::bind_texture(cx, dv, live_id!(sierra_field), field);
        crate::fast_gi::bind_texture(cx, dv, live_id!(sierra_pulse_tex), self.pulses.as_ref().unwrap_or(blank));
        let key = map_key(&volume.look);
        let ripple = self.ripples.iter().find(|(k, _)| *k == key).map_or(fallback, |(_, t)| t);
        crate::fast_gi::bind_texture(cx, dv, live_id!(sierra_ripple), ripple);
        crate::fast_gi::bind_texture(cx, dv, live_id!(sierra_atlas), self.atlas.as_ref().unwrap_or(fallback));
    }
}
