//! The Mock-Blackwell's 3D engine object: the state a channel's 3D class holds, its clears and
//! its draws.
//!
//! Like the rest of the mock it decides nothing from what it expects the driver to do. Every
//! method on subchannel 0 lands in a register of the method's number; a `CLEAR_SURFACE` or a
//! draw reads the registers back and works through the channel's own page tables. Work that
//! needs a register the driver never wrote is refused and stops the channel: the mock assumes
//! no default.
//!
//! Colour targets are 8-bit UNORM or 16/32-bit float, depth is ZF32, with one
//! layer and one sample. Indexed and non-indexed triangle lists use the bound
//! vertex and pixel programs. Pitch colour is legal only without depth.
//!
//! # The rasterizer
//!
//! A deterministic software model: the same methods and memory always give the same texels.
//! It is exact about what it defines and makes no claim to match silicon bit for bit; Layer B
//! compares the two.
//!
//! 1. Programs. A stage's program address names its 128-byte program header, the code follows
//!    it, and constant bank 0 is the buffer bound to the stage's binding group when the bind
//!    was sent. The stages run on the SM interpreter the compute launches use
//!    (`mock_hw::run_thread`). An `ALD`, `AST` or `IPA` of an attribute the program's header
//!    does not declare, and a `KILL` under a header that says the program kills nothing, are
//!    refused.
//! 2. Vertices. The vertex program runs once per vertex. `ALD` reads generic attribute `n`
//!    (address `0x80 + 16n`) from the stream `SET_VERTEX_ATTRIBUTE_A(n)` names, element
//!    `vertex` or, in a per-instance stream, `base instance + instance`; lanes the attribute
//!    does not have read 0, 0, 0, 1. Instance and vertex id read at `0x2F8` and `0x2FC`.
//! 3. Clipping. A triangle is clipped in clip space against `z >= 0` and `z <= w`; a new
//!    corner is `inside + t * (outside - inside)` with `t = d_inside / (d_inside - d_outside)`
//!    in f32, for the position and every attribute word, and the polygon is drawn as a fan.
//! 4. Window coordinates. `xw = x * (1 / w) * scale_x + offset_x` (and y, z) in f32, snapped
//!    to 8 subpixel bits, ties to even. The origin is the upper left, y grows downward.
//! 5. Coverage. With `E_ab(P) = (Xb - Xa) * (Py - Ya) - (Yb - Ya) * (Px - Xa)` in subpixel
//!    integers, a pixel is covered when its centre is inside all three edges, and on an edge
//!    only if that edge is a top or a left one. A triangle of zero area covers nothing.
//!    Winding is as seen on the screen: `E_01(v2) < 0` is counter-clockwise.
//! 6. Interpolation. With `b1 = E_20(P) / E_01(v2)` and `b2 = E_01(P) / E_01(v2)` in f32, a
//!    word with corner values `a0, a1, a2` is `(a0 + b1 * (a1 - a0)) + b2 * (a2 - a0)` at the
//!    pixel centre `P`. `IPA` gives that for window z (`0x78`), for `1 / w` (`0x7C`), for a
//!    screen-linear input as written and for a perspective input over w (`a_i * (1 / w_i)`),
//!    which the program multiplies by its own w. `0x70` and `0x74` are the centre itself. A
//!    constant input is the first vertex's word.
//! 7. Fragments. The pixel program runs on 2x2 quads at even coordinates, all four lanes
//!    whenever one is covered, so a lane's neighbours exist for its derivatives. A covered
//!    lane that was not killed is depth-tested (window z clamped to the viewport's depth
//!    range), blended and written: target `k` takes registers `R(4k)..R(4k+3)` at the
//!    program's exit, the lanes its header declares and the write mask lets through.
//!    A float goes to 8 bits as `(clamp(v, 0, 1) * 255 + 0.5)` truncated (NaN is 0); blending
//!    is `s * sf + d * df` in f32 on the clamped source and the stored byte over 255.
//! 8. Textures. A handle names a texture header and a sampler in the pools; one level of
//!    UNORM or float pixels in the layout the header selects. Texel coordinates are `u * width`, `v * height`. A point
//!    sample reads texel `floor`; a linear one the four around `x - 0.5`, the weights rounded
//!    to 8 bits, as `(t00 * (1 - fx) + t10 * fx) * (1 - fy) + (t01 * (1 - fx) + t11 * fx) * fy`.
//!    The minification filter applies when the coordinates move more than one texel a pixel
//!    (or a given level is above 0), else the magnification filter. For comparison samples
//!    the model reads ZF32 and compares before filtering, returning the visible fraction.

use crate::eng3d::*;
use crate::mock_hw::{run_quad, run_thread, Exec, Sm, TState, TexLevel, Thread, MOCK_STEP_BUDGET};
use crate::surface::{Surface3d, SurfaceFormat, SurfaceLayout, GOB_BYTES, GOB_WIDTH_BYTES, MAX_GOB_HEIGHT_LOG2, PITCH_TARGET_ALIGN};
use crate::GpuPtr;
use crate::tic::{entry_words, Tic, TicFormat, TicSource, Tsc, TscAddress, TscFilter, TIC_BYTES, TSC_BYTES};
use makepad_os_nv_sass::gfx::{Interp, Stage as SassStage};
use makepad_os_nv_sass::lower::{half_bits, half_float};
use makepad_os_nv_sass::isa::{IpaMode, ATTR_GENERIC, ATTR_GENERIC_END, ATTR_INSTANCE_ID, ATTR_POSITION, ATTR_VERTEX_ID};
use makepad_os_nv_sass::sph::{Sph, SPH_BYTES, SPH_TARGETS};
use std::collections::HashMap;

/// GPU memory as the channel whose work runs sees it. `Err` carries the address that has no
/// (or no writable) translation.
pub trait Mock3dMem {
    fn read(&mut self, va: u64, dst: &mut [u8]) -> Result<(), u64>;
    fn write(&mut self, va: u64, src: &[u8]) -> Result<(), u64>;
}

/// Why the engine stopped its channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault3d {
    /// A GPU VA without a valid (or writable) translation.
    Mmu(u64),
    /// A method or state the engine refuses.
    Bad(String),
}

/// What a method did, for the device's counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Done3d {
    /// A `CLEAR_SURFACE` ran.
    pub cleared: bool,
    /// Texels it wrote (colour and depth).
    pub texels: u64,
    /// Draws it rasterized (one an instance).
    pub draws: u64,
    /// Fragments the pixel program shaded (covered pixels, before the kill and the depth test).
    pub fragments: u64,
    /// Instructions the stage programs ran.
    pub sass_insts: u64,
}

/// Method numbers end below this (a 12-bit method field, in words).
const METHOD_END: u32 = 0x4000;
/// Attribute words a vertex program can write: the position, then the generics.
const OUT_WORDS: usize = ((ATTR_GENERIC_END - ATTR_POSITION) / 4) as usize;
/// Window coordinates are snapped to this many steps a pixel.
const SUBPIXEL: i64 = 256;
/// A corner further than this many pixels from the origin is refused: the edge functions are
/// 64-bit, and no guard-band clip is modelled.
const GUARD_BAND: f32 = 1_048_576.0;

/// One channel's 3D object.
pub struct Mock3d {
    /// The last value of every method, by `method / 4`; None until the driver wrote it.
    reg: Vec<Option<u32>>,
    /// Constant bank 0 of each binding group, as the selector stood when the group was bound:
    /// address and bytes.
    cbuf: [Option<(u64, u32)>; NVCE97_BIND_GROUPS as usize],
    /// The instance the draw running is of, counted from the draw's first.
    instance: u32,
    /// What runs now, for the message of a register it needs.
    doing: &'static str,
    /// The steps one stage of one draw may take (`MockConfig::step_budget`).
    step_budget: u64,
}

impl Default for Mock3d {
    fn default() -> Self {
        Mock3d::new()
    }
}

/// A half-open rectangle of texels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

impl Rect {
    fn clip(self, o: Rect) -> Rect {
        Rect { x0: self.x0.max(o.x0), y0: self.y0.max(o.y0), x1: self.x1.min(o.x1), y1: self.y1.min(o.y1) }
    }

    fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    fn texels(self) -> u64 {
        if self.is_empty() {
            0
        } else {
            u64::from(self.x1 - self.x0) * u64::from(self.y1 - self.y0)
        }
    }
}

/// A float as an 8-bit unsigned-normalized value. A NaN gives 0, as the conversion defines.
fn unorm8(f: f32) -> u8 {
    if f.is_nan() {
        0
    } else {
        (f.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
    }
}

fn bad<T>(why: String) -> Result<T, Fault3d> {
    Err(Fault3d::Bad(why))
}

/// `base + offset` as a GPU address. Both come from the driver's words: a sum past the top of
/// the address space is an address nothing maps, an MMU fault at `base`.
fn va_at(base: u64, offset: u64) -> Result<u64, Fault3d> {
    base.checked_add(offset).ok_or(Fault3d::Mmu(base))
}

/// Decode a colour texel in storage order, before TIC swizzle or BGRA remapping.
fn rgba(texel: &[u8]) -> [f32; 4] {
    core::array::from_fn(|i| match texel.len() {
        4 => f32::from(texel[i]) / 255.0,
        8 => half_float(u16::from_le_bytes(texel[2 * i..][..2].try_into().unwrap())),
        16 => f32::from_le_bytes(texel[4 * i..][..4].try_into().unwrap()),
        _ => unreachable!(),
    })
}

fn store_color(texel: &mut [u8], format: SurfaceFormat, color: [f32; 4], mask: [bool; 4]) {
    for k in (0..4).filter(|&k| mask[k]) {
        match format {
            SurfaceFormat::Bgra8 => texel[[2, 1, 0, 3][k]] = unorm8(color[k]),
            SurfaceFormat::Rgba8 => texel[k] = unorm8(color[k]),
            SurfaceFormat::Rgba16F => texel[2 * k..][..2].copy_from_slice(&half_bits(color[k]).to_le_bytes()),
            SurfaceFormat::Rgba32F => texel[4 * k..][..4].copy_from_slice(&color[k].to_le_bytes()),
            SurfaceFormat::Depth32F => unreachable!(),
        }
    }
}

impl Mock3d {
    pub fn new() -> Mock3d {
        Mock3d::with_step_budget(MOCK_STEP_BUDGET)
    }

    /// An object whose programs may take `step_budget` steps a stage a draw.
    pub fn with_step_budget(step_budget: u64) -> Mock3d {
        Mock3d { reg: vec![None; (METHOD_END / 4) as usize], cbuf: [None; NVCE97_BIND_GROUPS as usize], instance: 0, doing: "a clear", step_budget }
    }

    /// The last value the driver wrote to `method`.
    pub fn reg(&self, method: u32) -> Option<u32> {
        self.reg.get((method / 4) as usize).copied().flatten()
    }

    /// A register the work that runs needs: refused when the driver never wrote it.
    fn need(&self, method: u32, name: &str) -> Result<u32, Fault3d> {
        self.reg(method).ok_or_else(|| Fault3d::Bad(format!("{} before {name} ({method:#06x}) was written", self.doing)))
    }

    /// A 64-bit address from its upper and lower method.
    fn need_va(&self, upper: u32, lower: u32, name: &str) -> Result<u64, Fault3d> {
        Ok(u64::from(self.need(upper, name)?) << 32 | u64::from(self.need(lower, name)?))
    }

    /// One method on the 3D subchannel.
    pub fn method(&mut self, method: u32, data: u32, mem: &mut dyn Mock3dMem) -> Result<Done3d, Fault3d> {
        if method % 4 != 0 || method >= METHOD_END {
            return bad(format!("3D method {method:#x}: no such method"));
        }
        let invalid = match method {
            NVCE97_SET_CLEAR_SURFACE_CONTROL => data != NVCE97_CLEAR_SURFACE_CONTROL_USE_CLEAR_RECT,
            NVCE97_SET_ZT_SELECT => data > 1,
            NVCE97_SET_ANTI_ALIAS => data != NVCE97_ANTI_ALIAS_SAMPLES_MODE_1X1,
            NVCE97_SET_PRIMITIVE_TOPOLOGY_CONTROL | NVCE97_SET_BLEND_STATE_PER_TARGET | NVCE97_SET_ANTI_ALIAS_ENABLE => data != 1,
            NVCE97_SET_DRAW_CONTROL_A => data & NVCE97_DRAW_CONTROL_A_TOPOLOGY_MASK != 0,
            NVCE97_SET_CONSTANT_BUFFER_SELECTOR_A => data == 0 || data > NVCE97_CONSTANT_BUFFER_MAX_SIZE || data % 256 != 0,
            0x133C..=0x1350 | 0x1358 => true, // Global blend equations
            0x0E00..0x0F00 if matches!(method & 15, 4 | 8) => data & 0xFFFF > 0x4000 || data >> 16 > 0x4000,
            0x1C00..0x1E00 if method & 15 == 12 => data == 0,
            0x1160..=0x11DC if data & NVCE97_VERTEX_ATTRIBUTE_SOURCE_INACTIVE != 0 => data != NVCE97_INACTIVE_R32_FLOAT,
            _ => false,
        };
        if invalid {
            return bad(format!("CLASS_ERROR: invalid 3D method {method:#06x} = {data:#x}"));
        }
        self.reg[(method / 4) as usize] = Some(data);
        let group = method.wrapping_sub(nvce97_bind_group_constant_buffer(0));
        // The layout conflict traps at the first clear or draw. Intermediate
        // register writes can transiently describe the next pass's targets.
        if matches!(method, NVCE97_CLEAR_SURFACE | NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_B | NVCE97_DRAW_INDEX_BUFFER_BEGIN_END_B) {
            self.check_layouts()?;
        }
        match method {
            NVCE97_CLEAR_SURFACE => {
                self.doing = "a clear";
                self.clear(data, mem)
            }
            _ if group % 32 == 0 && group / 32 < NVCE97_BIND_GROUPS => {
                self.doing = "a constant buffer bind";
                self.bind_cbuf(group / 32, data)
            }
            NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_B | NVCE97_DRAW_INDEX_BUFFER_BEGIN_END_B => {
                let indexed = method == NVCE97_DRAW_INDEX_BUFFER_BEGIN_END_B;
                self.doing = if indexed { "an indexed draw" } else { "a draw" };
                let control = self.need(NVCE97_SET_DRAW_CONTROL_A, "SET_DRAW_CONTROL_A")?;
                let iterated = NVCE97_DRAW_CONTROL_A_INSTANCE_ITERATE_ENABLE | NVCE97_DRAW_CONTROL_A_INSTANCE_ID_FIRST << NVCE97_DRAW_CONTROL_A_INSTANCE_ID_SHIFT;
                if control != iterated {
                    return bad(format!("SET_DRAW_CONTROL_A {control:#x}: an iterated draw with ids from the first instance only"));
                }
                let topology = self.need(NVCE97_SET_PRIMITIVE_TOPOLOGY, "SET_PRIMITIVE_TOPOLOGY")?;
                let instances = self.need(NVCE97_SET_DRAW_CONTROL_B, "SET_DRAW_CONTROL_B")?;
                let (first, index) = match indexed {
                    true => (self.need(NVCE97_DRAW_INDEX_BUFFER_BEGIN_END_A, "DRAW_INDEX_BUFFER_BEGIN_END_A")?, Some(self.index_bytes()?)),
                    false => (self.need(NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_A, "DRAW_VERTEX_ARRAY_BEGIN_END_A")?, None),
                };
                // Each instance as its own draw: ids from 0, its stream-1 record at base + id.
                let mut done = Done3d::default();
                for i in 0..instances {
                    self.instance = i;
                    let d = self.draw(topology, first, data, index, mem)?;
                    done = Done3d { cleared: false, texels: done.texels + d.texels, draws: done.draws + d.draws, fragments: done.fragments + d.fragments, sass_insts: done.sass_insts + d.sass_insts };
                }
                Ok(done)
            }
            _ => Ok(Done3d::default()),
        }
    }

    /// `BIND_GROUP_CONSTANT_BUFFER(group)`: the selector's buffer becomes the group's bank 0.
    fn bind_cbuf(&mut self, group: u32, data: u32) -> Result<Done3d, Fault3d> {
        if data >> 4 & 0x1F != 0 {
            return bad(format!("a bind of constant buffer slot {}: bank 0 only", data >> 4 & 0x1F));
        }
        self.cbuf[group as usize] = if data & NVCE97_BIND_GROUP_CONSTANT_BUFFER_VALID != 0 {
            let bytes = self.need(NVCE97_SET_CONSTANT_BUFFER_SELECTOR_A, "SET_CONSTANT_BUFFER_SELECTOR_A")?;
            Some((self.need_va(NVCE97_SET_CONSTANT_BUFFER_SELECTOR_B, NVCE97_SET_CONSTANT_BUFFER_SELECTOR_C, "SET_CONSTANT_BUFFER_SELECTOR_B/C")?, bytes))
        } else {
            None
        };
        Ok(Done3d::default())
    }

    // --- Targets ---

    /// All active colour targets and the depth target must share the same layout.
    fn check_layouts(&self) -> Result<(), Fault3d> {
        let select = self.need(NVCE97_SET_CT_SELECT, "SET_CT_SELECT")?;
        if select & 0xF > NVCE97_COLOR_TARGETS {
            return bad("CLASS_ERROR: too many colour outputs".into());
        }
        let mut pitch = (self.need(NVCE97_SET_ZT_SELECT, "SET_ZT_SELECT")? == 1).then_some(false);
        for output in 0..(select & 0xF) {
            let t = select >> (4 + 3 * output) & 7;
            let is_pitch = self.need(nvce97_set_color_target_memory(t), "SET_COLOR_TARGET_MEMORY")? & NVCE97_CT_MEMORY_LAYOUT_PITCH != 0;
            if pitch.replace(is_pitch).is_some_and(|p| p != is_pitch) {
                return bad("CLASS_ERROR (0x3): pitch colour mixed with a block-linear target".into());
            }
        }
        Ok(())
    }

    /// The colour target of output `output`, for `verb` ("a clear of", "a draw to").
    fn color_target(&self, output: u32, verb: &str) -> Result<Surface3d, Fault3d> {
        let select = self.need(NVCE97_SET_CT_SELECT, "SET_CT_SELECT")?;
        if output >= select & 0xF {
            return bad(format!("{verb} colour output {output}: {} bound", select & 0xF));
        }
        let t = select >> (4 + 3 * output) & 7;
        let ptr = GpuPtr(self.need_va(nvce97_set_color_target_a(t), nvce97_set_color_target_b(t), "SET_COLOR_TARGET_A/B")?);
        let width = self.need(nvce97_set_color_target_width(t), "SET_COLOR_TARGET_WIDTH")?;
        let h = self.need(nvce97_set_color_target_height(t), "SET_COLOR_TARGET_HEIGHT")?;
        let format = match self.need(nvce97_set_color_target_format(t), "SET_COLOR_TARGET_FORMAT")? {
            NVCE97_CT_FORMAT_A8B8G8R8 => SurfaceFormat::Rgba8,
            NVCE97_CT_FORMAT_A8R8G8B8 => SurfaceFormat::Bgra8,
            NVCE97_CT_FORMAT_RF16_GF16_BF16_AF16 => SurfaceFormat::Rgba16F,
            NVCE97_CT_FORMAT_RF32_GF32_BF32_AF32 => SurfaceFormat::Rgba32F,
            f => return bad(format!("{verb} unsupported colour format {f:#x}")),
        };
        let memory = self.need(nvce97_set_color_target_memory(t), "SET_COLOR_TARGET_MEMORY")?;
        let third = self.need(nvce97_set_color_target_third_dimension(t), "SET_COLOR_TARGET_THIRD_DIMENSION")?;
        let layer = self.need(nvce97_set_color_target_layer(t), "SET_COLOR_TARGET_LAYER")?;
        let array_pitch = self.need(nvce97_set_color_target_array_pitch(t), "SET_COLOR_TARGET_ARRAY_PITCH")?;
        if third != 1 || layer != 0 {
            return bad(format!("{verb} a colour target of {third} layers from layer {layer}: one layer only"));
        }
        let bpp = format.bytes_per_texel();
        if memory == NVCE97_CT_MEMORY_LAYOUT_PITCH {
            if width == 0 || width % PITCH_TARGET_ALIGN != 0 || ptr.0 % u64::from(PITCH_TARGET_ALIGN) != 0 || array_pitch != 0 {
                return bad(format!("invalid pitch colour target at {ptr:?}, rows {width} bytes"));
            }
            return Ok(Surface3d { ptr, pitch: width, w: width / bpp, h, format, layout: SurfaceLayout::Pitch });
        }
        let pitch = width.checked_mul(bpp).ok_or_else(|| Fault3d::Bad("colour target pitch overflow".into()))?;
        let gob_height_log2 = (memory >> NVCE97_CT_MEMORY_BLOCK_HEIGHT_SHIFT & 0xF) as u8;
        let layout = SurfaceLayout::BlockLinear { gob_height_log2 };
        if memory & !0xF0 != 0 || gob_height_log2 > MAX_GOB_HEIGHT_LOG2 || pitch == 0
            || pitch % GOB_WIDTH_BYTES != 0 || ptr.0 % GOB_BYTES != 0 || layout.byte_len(pitch, h) != u64::from(array_pitch) << 2 {
            return bad(format!("invalid block-linear colour target at {ptr:?}, {width}x{h}, memory {memory:#x}, layer {array_pitch}"));
        }
        Ok(Surface3d { ptr, pitch, w: width, h, format, layout })
    }

    fn depth_target(&self, verb: &str) -> Result<Surface3d, Fault3d> {
        let ptr = GpuPtr(self.need_va(NVCE97_SET_ZT_A, NVCE97_SET_ZT_B, "SET_ZT_A/B")?);
        let format = self.need(NVCE97_SET_ZT_FORMAT, "SET_ZT_FORMAT")?;
        let block = self.need(NVCE97_SET_ZT_BLOCK_SIZE, "SET_ZT_BLOCK_SIZE")?;
        let array_pitch = self.need(NVCE97_SET_ZT_ARRAY_PITCH, "SET_ZT_ARRAY_PITCH")?;
        let (w, h, c) = (self.need(NVCE97_SET_ZT_SIZE_A, "SET_ZT_SIZE_A")?, self.need(NVCE97_SET_ZT_SIZE_B, "SET_ZT_SIZE_B")?, self.need(NVCE97_SET_ZT_SIZE_C, "SET_ZT_SIZE_C")?);
        if format != NVCE97_ZT_FORMAT_ZF32 || c != 1 || block & !0xF0 != 0 || w % (GOB_WIDTH_BYTES / 4) != 0 {
            return bad(format!("{verb} invalid depth format, layer count, block size or width"));
        }
        let log2 = (block >> NVCE97_ZT_BLOCK_SIZE_HEIGHT_SHIFT) as u8;
        let target = Surface3d::depth(ptr, w, h, log2).map_err(|e| Fault3d::Bad(format!("{verb} depth target: {e}")))?;
        if u64::from(array_pitch) << 2 != target.byte_len() {
            return bad(format!("{verb} inconsistent depth array pitch {array_pitch}"));
        }
        Ok(target)
    }

    fn surface_clip(&self) -> Result<Rect, Fault3d> {
        let (ch, cv) = (self.need(NVCE97_SET_SURFACE_CLIP_HORIZONTAL, "SET_SURFACE_CLIP_HORIZONTAL")?, self.need(NVCE97_SET_SURFACE_CLIP_VERTICAL, "SET_SURFACE_CLIP_VERTICAL")?);
        let (x, y) = (ch & 0xFFFF, cv & 0xFFFF);
        Ok(Rect { x0: x, y0: y, x1: x + (ch >> 16), y1: y + (cv >> 16) })
    }

    /// Scissor 0 when it is on.
    fn scissor(&self) -> Result<Option<Rect>, Fault3d> {
        if self.need(nvce97_set_scissor_enable(0), "SET_SCISSOR_ENABLE(0)")? & 1 == 0 {
            return Ok(None);
        }
        let (sh, sv) = (self.need(nvce97_set_scissor_horizontal(0), "SET_SCISSOR_HORIZONTAL(0)")?, self.need(nvce97_set_scissor_vertical(0), "SET_SCISSOR_VERTICAL(0)")?);
        Ok(Some(Rect { x0: sh & 0xFFFF, y0: sv & 0xFFFF, x1: sh >> 16, y1: sv >> 16 }))
    }

    fn viewport_clip(&self) -> Result<Rect, Fault3d> {
        let (vh, vv) = (self.need(nvce97_set_viewport_clip_horizontal(0), "SET_VIEWPORT_CLIP_HORIZONTAL(0)")?, self.need(nvce97_set_viewport_clip_vertical(0), "SET_VIEWPORT_CLIP_VERTICAL(0)")?);
        let (x, y) = (vh & 0xFFFF, vv & 0xFFFF);
        Ok(Rect { x0: x, y0: y, x1: x + (vh >> 16), y1: y + (vv >> 16) })
    }

    // --- Clears ---

    fn clear_rect(&self, target: &Surface3d) -> Result<Rect, Fault3d> {
        let control = self.need(NVCE97_SET_CLEAR_SURFACE_CONTROL, "SET_CLEAR_SURFACE_CONTROL")?;
        if control != NVCE97_CLEAR_SURFACE_CONTROL_USE_CLEAR_RECT {
            return bad(format!("invalid clear control {control:#x}"));
        }
        let x = self.need(NVCE97_SET_CLEAR_RECT_HORIZONTAL, "SET_CLEAR_RECT_HORIZONTAL")?;
        let y = self.need(NVCE97_SET_CLEAR_RECT_VERTICAL, "SET_CLEAR_RECT_VERTICAL")?;
        let size = Rect { x0: 0, y0: 0, x1: target.w, y1: target.h };
        let rect = Rect { x0: x & 0xFFFF, y0: y & 0xFFFF, x1: x >> 16, y1: y >> 16 };
        Ok(rect.clip(size).clip(self.surface_clip()?))
    }

    fn clear(&mut self, flags: u32, mem: &mut dyn Mock3dMem) -> Result<Done3d, Fault3d> {
        if flags >> 10 != 0 {
            return bad(format!("a clear of layer {}: one layer only", flags >> 10));
        }
        if flags & NVCE97_CLEAR_SURFACE_STENCIL_ENABLE != 0 {
            return bad("a stencil clear: no stencil target is modelled".into());
        }
        let mut texels = 0;
        let channels = [NVCE97_CLEAR_SURFACE_R_ENABLE, NVCE97_CLEAR_SURFACE_G_ENABLE, NVCE97_CLEAR_SURFACE_B_ENABLE, NVCE97_CLEAR_SURFACE_A_ENABLE].map(|bit| flags & bit != 0);
        if channels.contains(&true) {
            let target = self.color_target((flags >> NVCE97_CLEAR_SURFACE_MRT_SELECT_SHIFT) & 0xF, "a clear of")?;
            let mut color = [0.0; 4];
            for (i, c) in color.iter_mut().enumerate() {
                *c = f32::from_bits(self.need(nvce97_set_color_clear_value(i as u32), "SET_COLOR_CLEAR_VALUE")?);
            }
            texels += self.clear_target(target, color, channels, mem)?;
        }
        if flags & NVCE97_CLEAR_SURFACE_Z_ENABLE != 0 {
            if self.need(NVCE97_SET_ZT_SELECT, "SET_ZT_SELECT")? & 1 == 0 {
                return bad("a depth clear with no depth target selected".into());
            }
            let target = self.depth_target("a clear of")?;
            let z = f32::from_bits(self.need(NVCE97_SET_Z_CLEAR_VALUE, "SET_Z_CLEAR_VALUE")?);
            texels += self.clear_target(target, [z; 4], [true; 4], mem)?;
        }
        Ok(Done3d { cleared: true, texels, ..Done3d::default() })
    }

    fn clear_target(&self, target: Surface3d, color: [f32; 4], channels: [bool; 4], mem: &mut dyn Mock3dMem) -> Result<u64, Fault3d> {
        let rect = self.clear_rect(&target)?;
        if rect.is_empty() {
            return Ok(0);
        }
        let bpp = target.format.bytes_per_texel();
        // Each block-linear row is contiguous for 16 bytes at a time.
        let span = match target.layout {
            SurfaceLayout::Pitch => rect.x1 - rect.x0,
            SurfaceLayout::BlockLinear { .. } => 16 / bpp,
        };
        let mut run = vec![0u8; (span * bpp) as usize];
        let all = channels == [true; 4];
        if all {
            for texel in run.chunks_exact_mut(bpp as usize) {
                if target.format.is_depth() {
                    texel.copy_from_slice(&color[0].to_le_bytes());
                } else {
                    store_color(texel, target.format, color, channels);
                }
            }
        }
        for y in rect.y0..rect.y1 {
            let mut x = rect.x0;
            while x < rect.x1 {
                let n = (rect.x1 - x).min(span - x % span);
                let bytes = &mut run[..(n * bpp) as usize];
                let va = va_at(target.ptr.0, target.texel_offset(x, y))?;
                if !all {
                    mem.read(va, bytes).map_err(Fault3d::Mmu)?;
                    for texel in bytes.chunks_exact_mut(bpp as usize) {
                        store_color(texel, target.format, color, channels);
                    }
                }
                mem.write(va, bytes).map_err(Fault3d::Mmu)?;
                x += n;
            }
        }
        Ok(rect.texels())
    }

    // --- Draws ---

    /// The program of `stage`: its header (checked), where its code starts, and bank 0.
    fn program(&self, stage: Stage, mem: &mut dyn Mock3dMem) -> Result<Program, Fault3d> {
        let slot = stage.pipeline_slot();
        let word = self.need(nvce97_set_pipeline_shader(slot), "SET_PIPELINE_SHADER")?;
        if word != (NVCE97_PIPELINE_SHADER_ENABLE | slot << NVCE97_PIPELINE_SHADER_TYPE_SHIFT) {
            return bad(format!("a draw with pipeline slot {slot} holding {word:#x}: no {stage:?} program is enabled there"));
        }
        let addr = self.need_va(nvce97_set_pipeline_program_address_a(slot), nvce97_set_pipeline_program_address_b(slot), "SET_PIPELINE_PROGRAM_ADDRESS")?;
        let prefetch = self.need(nvce97_set_pipeline_program_prefetch(slot), "SET_PIPELINE_PROGRAM_PREFETCH")?;
        if !(1..=127).contains(&prefetch) {
            return bad(format!("the {stage:?} program: invalid prefetch {prefetch}"));
        }
        let regs = self.need(nvce97_set_pipeline_register_count(slot), "SET_PIPELINE_REGISTER_COUNT")?;
        let group = self.need(nvce97_set_pipeline_binding(slot), "SET_PIPELINE_BINDING")?;
        if regs == 0 || regs > 255 || group >= NVCE97_BIND_GROUPS {
            return bad(format!("the {stage:?} program: {regs} registers, binding group {group}"));
        }
        let mut raw = [0u8; SPH_BYTES];
        mem.read(addr, &mut raw).map_err(Fault3d::Mmu)?;
        let sph = Sph::from_bytes(&raw);
        let sass_stage = if stage == Stage::Vertex { SassStage::Vertex } else { SassStage::Fragment };
        sph.validate(sass_stage).map_err(|e| Fault3d::Bad(format!("the {stage:?} program at {addr:#x}: {e}")))?;
        let mut cbuf0 = Vec::new();
        if let Some((va, bytes)) = self.cbuf[group as usize] {
            cbuf0.resize(bytes as usize, 0);
            mem.read(va, &mut cbuf0).map_err(Fault3d::Mmu)?;
        }
        Ok(Program { sph, sm: Sm { prog: va_at(addr, SPH_BYTES as u64)?, cbuf0, decoded: HashMap::new(), steps: 0, budget: self.step_budget, regs: regs as usize } })
    }

    fn blend(&self, target: u32) -> Result<Option<BlendEquations>, Fault3d> {
        if self.need(nvce97_set_blend(target), "SET_BLEND")? & 1 == 0 {
            return Ok(None);
        }
        let base = nvce97_set_blend_per_target(target);
        let equation = |start| {
            let op = self.need(start, "SET_BLEND_PER_TARGET_OP")?;
            let src = self.need(start + 4, "SET_BLEND_PER_TARGET_SOURCE_COEFF")?;
            let dst = self.need(start + 8, "SET_BLEND_PER_TARGET_DEST_COEFF")?;
            let known = |f: u32| matches!(f, 0x4000 | 0x4001 | 0x4300..=0x4307);
            if !matches!(op, 0x8006..=0x8008 | 0x800A | 0x800B) || !known(src) || !known(dst) {
                return bad(format!("target {target} blending with operation {op:#x} and factors {src:#x}, {dst:#x}: not modelled"));
            }
            Ok([op, src, dst])
        };
        let color = equation(base + 4)?;
        let separate = self.need(base, "SET_BLEND_PER_TARGET_SEPARATE_FOR_ALPHA")? & 1 != 0;
        Ok(Some([color, if separate { equation(base + 16)? } else { color }]))
    }

    /// Everything a draw reads from the registers besides its programs and vertex streams.
    fn draw_state(&self, fs: &Sph) -> Result<DrawState, Fault3d> {
        let fixed = [
            (NVCE97_SET_WINDOW_ORIGIN, "SET_WINDOW_ORIGIN", NVCE97_WINDOW_ORIGIN_MODE_UPPER_LEFT, "an upper-left window origin"),
            (NVCE97_SET_VIEWPORT_SCALE_OFFSET, "SET_VIEWPORT_SCALE_OFFSET", 1, "the viewport transform on"),
            (NVCE97_SET_VIEWPORT_Z_CLIP, "SET_VIEWPORT_Z_CLIP", NVCE97_VIEWPORT_Z_CLIP_RANGE_ZERO_TO_POSITIVE_W, "clip-space depth from 0 to w"),
            (NVCE97_SET_VIEWPORT_CLIP_CONTROL, "SET_VIEWPORT_CLIP_CONTROL", 0x19, "clamping to the viewport depth range"),
            (0x0A18, "SET_VIEWPORT_COORDINATE_SWIZZLE", 0x6420, "identity swizzle"),
            (NVCE97_SET_PRIMITIVE_TOPOLOGY_CONTROL, "SET_PRIMITIVE_TOPOLOGY_CONTROL", 1, "separate primitive topology"),
            (NVCE97_SET_BLEND_STATE_PER_TARGET, "SET_BLEND_STATE_PER_TARGET", 1, "per-target blend equations"),
            (NVCE97_SET_ANTI_ALIAS_ENABLE, "SET_ANTI_ALIAS_ENABLE", 1, "strict rasterization"),
            (NVCE97_SET_ANTI_ALIAS, "SET_ANTI_ALIAS", NVCE97_ANTI_ALIAS_SAMPLES_MODE_1X1, "one sample a pixel"),
            (NVCE97_SET_STENCIL_TEST, "SET_STENCIL_TEST", 0, "no stencil test"),
        ];
        for (method, name, want, what) in fixed {
            let got = self.need(method, name)?;
            if got != want {
                return bad(format!("a draw with {name} {got:#x}: this device models {what} only"));
            }
        }
        for slot in (0..NVCE97_PIPELINE_SLOTS).filter(|&s| s != Stage::Vertex.pipeline_slot() && s != Stage::Fragment.pipeline_slot()) {
            if self.need(nvce97_set_pipeline_shader(slot), "SET_PIPELINE_SHADER")? & NVCE97_PIPELINE_SHADER_ENABLE != 0 {
                return bad(format!("a draw with a program in pipeline slot {slot}: vertex and pixel programs only"));
            }
        }
        let f = |method: u32, name: &str| self.need(method, name).map(f32::from_bits);
        let scale = [f(nvce97_set_viewport_scale_x(0), "SET_VIEWPORT_SCALE_X(0)")?, f(nvce97_set_viewport_scale_y(0), "SET_VIEWPORT_SCALE_Y(0)")?, f(nvce97_set_viewport_scale_z(0), "SET_VIEWPORT_SCALE_Z(0)")?];
        let offset = [f(nvce97_set_viewport_offset_x(0), "SET_VIEWPORT_OFFSET_X(0)")?, f(nvce97_set_viewport_offset_y(0), "SET_VIEWPORT_OFFSET_Y(0)")?, f(nvce97_set_viewport_offset_z(0), "SET_VIEWPORT_OFFSET_Z(0)")?];
        let z_range = [f(nvce97_set_viewport_clip_min_z(0), "SET_VIEWPORT_CLIP_MIN_Z(0)")?, f(nvce97_set_viewport_clip_max_z(0), "SET_VIEWPORT_CLIP_MAX_Z(0)")?];
        if !(z_range[0] <= z_range[1]) {
            return bad(format!("a viewport depth range from {} to {}", z_range[0], z_range[1]));
        }

        let mut clip = self.surface_clip()?.clip(self.viewport_clip()?);
        if let Some(s) = self.scissor()? {
            clip = clip.clip(s);
        }
        let outputs = self.need(NVCE97_SET_CT_SELECT, "SET_CT_SELECT")? & 0xF;
        if outputs > NVCE97_COLOR_TARGETS {
            return bad(format!("a draw to {outputs} colour outputs: the class has {NVCE97_COLOR_TARGETS}"));
        }
        let mut colors = Vec::new();
        for output in 0..outputs {
            let target = self.color_target(output, "a draw to")?;
            clip = clip.clip(Rect { x0: 0, y0: 0, x1: target.w, y1: target.h });
            let t = self.need(NVCE97_SET_CT_SELECT, "SET_CT_SELECT")? >> (4 + 3 * output) & 7;
            let write = self.need(nvce97_set_ct_write(t), "SET_CT_WRITE")?;
            let blend = self.blend(t)?;
            // The lanes the program writes and the mask lets through.
            let declared = if output < u32::from(SPH_TARGETS) { fs.target_mask(output as u8) } else { 0 };
            let mask: [bool; 4] = core::array::from_fn(|c| declared >> c & 1 != 0 && write >> (4 * c) & 1 != 0);
            colors.push(ColorOut { target, mask, blend });
        }
        let depth = if self.need(NVCE97_SET_DEPTH_TEST, "SET_DEPTH_TEST")? & 1 != 0 {
            if self.need(NVCE97_SET_ZT_SELECT, "SET_ZT_SELECT")? & 1 == 0 {
                return bad("a draw with a depth test and no depth target selected".into());
            }
            let target = self.depth_target("a draw to")?;
            clip = clip.clip(Rect { x0: 0, y0: 0, x1: target.w, y1: target.h });
            let func = self.need(NVCE97_SET_DEPTH_FUNC, "SET_DEPTH_FUNC")?.wrapping_sub(NVCE97_DEPTH_FUNC_OGL_NEVER);
            if func > 7 {
                return bad(format!("a depth function {:#x}", func.wrapping_add(NVCE97_DEPTH_FUNC_OGL_NEVER)));
            }
            Some(DepthState { target, func, write: self.need(NVCE97_SET_DEPTH_WRITE, "SET_DEPTH_WRITE")? & 1 != 0 })
        } else {
            None
        };

        // Which winding (counter-clockwise on the screen or not) is dropped.
        let cull_ccw = if self.need(NVCE97_OGL_SET_CULL, "OGL_SET_CULL")? & 1 != 0 {
            let front_ccw = match self.need(NVCE97_OGL_SET_FRONT_FACE, "OGL_SET_FRONT_FACE")? {
                NVCE97_OGL_FRONT_FACE_CCW => true,
                NVCE97_OGL_FRONT_FACE_CW => false,
                v => return bad(format!("a front face {v:#x}")),
            };
            match self.need(NVCE97_OGL_SET_CULL_FACE, "OGL_SET_CULL_FACE")? {
                NVCE97_OGL_CULL_FACE_FRONT => Some(front_ccw),
                NVCE97_OGL_CULL_FACE_BACK => Some(!front_ccw),
                v => return bad(format!("a cull face {v:#x}: front or back only")),
            }
        } else {
            None
        };
        Ok(DrawState { scale, offset, z_range, clip, colors, depth, cull_ccw, base_instance: self.need(NVCE97_SET_GLOBAL_BASE_INSTANCE_INDEX, "SET_GLOBAL_BASE_INSTANCE_INDEX")? })
    }

    /// The bytes of one index, as `SET_INDEX_BUFFER_E` says.
    fn index_bytes(&self) -> Result<u64, Fault3d> {
        match self.need(NVCE97_SET_INDEX_BUFFER_E, "SET_INDEX_BUFFER_E")? {
            NVCE97_INDEX_SIZE_TWO_BYTES => Ok(2),
            NVCE97_INDEX_SIZE_FOUR_BYTES => Ok(4),
            size => bad(format!("an index buffer of index size {size:#x}: 16-bit and 32-bit indices only")),
        }
    }

    /// One instance of `count` vertices from `first`: vertices `first..` of the streams, or,
    /// with `index` (the bytes of one), the vertices indices `first..` of the index buffer name.
    fn draw(&self, topology: u32, first: u32, count: u32, index: Option<u64>, mem: &mut dyn Mock3dMem) -> Result<Done3d, Fault3d> {
        if topology != NVCE97_BEGIN_OP_TRIANGLES {
            return bad(format!("a draw of topology {topology}: triangle lists only"));
        }
        let mut vs = self.program(Stage::Vertex, mem)?;
        let mut fs = self.program(Stage::Fragment, mem)?;
        let st = self.draw_state(&fs.sph)?;
        if !(0..4).all(|c| vs.sph.vertex_output(ATTR_POSITION + 4 * c)) {
            return bad("a draw with a vertex program that does not write its position".into());
        }
        let mut done = Done3d { draws: 1, ..Done3d::default() };
        let mut textures = HashMap::new();

        // `count` is the driver's word: an absurd one must not take the host's memory.
        let mut corners = Vec::new();
        if corners.try_reserve_exact(count as usize).is_err() {
            return bad(format!("a draw of {count} vertices: more than this device holds"));
        }
        // The index buffer: where, how many bytes, the bytes of an index, and the base vertex.
        let indices = match index {
            Some(bytes) => {
                if self.index_bytes()? != bytes {
                    return bad(format!("a draw of {bytes}-byte indices from an index buffer set to another index size"));
                }
                let base = u64::from(self.need(NVCE97_SET_INDEX_BUFFER_A, "SET_INDEX_BUFFER_A")? & 0xFF) << 32 | u64::from(self.need(NVCE97_SET_INDEX_BUFFER_B, "SET_INDEX_BUFFER_B")?);
                let size = u64::from(self.need(NVCE97_SET_INDEX_BUFFER_SIZE_A, "SET_INDEX_BUFFER_SIZE_A")? & 0xFF) << 32 | u64::from(self.need(NVCE97_SET_INDEX_BUFFER_SIZE_B, "SET_INDEX_BUFFER_SIZE_B")?);
                Some((base, size, bytes, self.need(NVCE97_SET_GLOBAL_BASE_VERTEX_INDEX, "SET_GLOBAL_BASE_VERTEX_INDEX")?))
            }
            None => None,
        };
        for k in 0..count {
            let vertex = match indices {
                None => first.wrapping_add(k),
                Some((base, size, bytes, base_vertex)) => {
                    let at = (u64::from(first) + u64::from(k)) * bytes;
                    if at + bytes > size {
                        return bad(format!("index {} of the index buffer: byte {at} of its {size}", u64::from(first) + u64::from(k)));
                    }
                    let mut b = [0u8; 4];
                    mem.read(va_at(base, at)?, &mut b[..bytes as usize]).map_err(Fault3d::Mmu)?;
                    u32::from_le_bytes(b).wrapping_add(base_vertex)
                }
            };
            let mut env = VertexEnv { m: self, mem: &mut *mem, sph: &vs.sph, textures: &mut textures, vertex, instance: self.instance, base_instance: st.base_instance, out: vec![0; OUT_WORDS], insts: 0 };
            let mut t = Thread::new(vs.sm.regs, 0);
            let ran = run_thread(&mut env, &mut vs.sm, &mut t, [0; 3], &mut []);
            done.sass_insts += env.insts;
            ran?;
            if t.state != TState::Exit {
                return bad("a vertex program that stopped without exiting".into());
            }
            corners.push(env.out);
        }
        for tri in corners.chunks_exact(3) {
            // Clip space: the triangle against the near and the far plane, then a fan.
            let mut poly: Vec<Vec<u32>> = tri.to_vec();
            for far in [false, true] {
                poly = clip_polygon(poly, far);
            }
            for k in 1..poly.len().saturating_sub(1) {
                let Some(t) = Tri::new(&st, [&poly[0], &poly[k], &poly[k + 1]], &tri[0])? else { continue };
                self.raster(&st, &t, &mut fs, &mut textures, mem, &mut done)?;
            }
        }
        Ok(done)
    }

    /// Shades and writes the pixels `t` covers.
    fn raster(&self, st: &DrawState, t: &Tri, fs: &mut Program, textures: &mut Textures, mem: &mut dyn Mock3dMem, done: &mut Done3d) -> Result<(), Fault3d> {
        if st.cull_ccw == Some(t.area < 0) || st.clip.is_empty() {
            return Ok(());
        }
        // Pixels whose centre can lie inside the triangle's bounds, inside the clip.
        let lo = |v: [i64; 3]| (v.into_iter().min().unwrap_or(0) - SUBPIXEL / 2 + SUBPIXEL - 1).div_euclid(SUBPIXEL);
        let hi = |v: [i64; 3]| (v.into_iter().max().unwrap_or(0) - SUBPIXEL / 2).div_euclid(SUBPIXEL) + 1;
        let (x0, x1) = (lo(t.x).max(i64::from(st.clip.x0)), hi(t.x).min(i64::from(st.clip.x1)));
        let (y0, y1) = (lo(t.y).max(i64::from(st.clip.y0)), hi(t.y).min(i64::from(st.clip.y1)));
        if x0 >= x1 || y0 >= y1 {
            return Ok(());
        }
        for qy in ((y0 & !1)..y1).step_by(2) {
            for qx in ((x0 & !1)..x1).step_by(2) {
                let at = |k: usize| (qx + (k as i64 & 1), qy + (k as i64 >> 1));
                let covered: [bool; 4] = core::array::from_fn(|k| {
                    let (px, py) = at(k);
                    (x0..x1).contains(&px) && (y0..y1).contains(&py) && t.covers(px, py)
                });
                if !covered.contains(&true) {
                    continue;
                }
                let mut env = FragmentEnv { m: self, mem: &mut *mem, sph: &fs.sph, textures: &mut *textures, tri: t, qx, qy, killed: [false; 4], insts: 0 };
                let mut lanes: [Thread; 4] = core::array::from_fn(|k| Thread::new(fs.sm.regs, k as u32));
                let ran = run_quad(&mut env, &mut fs.sm, &mut lanes);
                done.sass_insts += env.insts;
                ran?;
                let killed = env.killed;
                for k in (0..4).filter(|&k| covered[k]) {
                    done.fragments += 1;
                    if killed[k] {
                        continue;
                    }
                    let (px, py) = at(k);
                    done.texels += self.write_pixel(st, t, &lanes[k], px as u32, py as u32, mem)?;
                }
            }
        }
        Ok(())
    }

    /// The depth test, the blend and the writes of one shaded pixel; the texels written.
    fn write_pixel(&self, st: &DrawState, t: &Tri, lane: &Thread, px: u32, py: u32, mem: &mut dyn Mock3dMem) -> Result<u64, Fault3d> {
        let mut texels = 0;
        let mut depth_write = None;
        if let Some(d) = &st.depth {
            let z = t.at(i64::from(px), i64::from(py), t.z).clamp(st.z_range[0], st.z_range[1]);
            let va = va_at(d.target.ptr.0, d.target.texel_offset(px, py))?;
            let mut old = [0u8; 4];
            mem.read(va, &mut old).map_err(Fault3d::Mmu)?;
            let old = f32::from_le_bytes(old);
            let pass = match d.func {
                0 => false,
                1 => z < old,
                2 => z == old,
                3 => z <= old,
                4 => z > old,
                5 => z != old,
                6 => z >= old,
                _ => true,
            };
            if !pass {
                return Ok(0);
            }
            if d.write {
                depth_write = Some((va, z));
            }
        }
        for (output, c) in st.colors.iter().enumerate() {
            if !c.mask.contains(&true) {
                continue;
            }
            let src: [f32; 4] = core::array::from_fn(|k| f32::from_bits(lane.get((4 * output + k) as u8)));
            let va = va_at(c.target.ptr.0, c.target.texel_offset(px, py))?;
            let mut raw = [0u8; 16];
            let texel = &mut raw[..c.target.format.bytes_per_texel() as usize];
            if c.blend.is_some() || c.mask != [true; 4] {
                mem.read(va, texel).map_err(Fault3d::Mmu)?;
            }
            let out = if let Some(blend) = c.blend {
                let mut dst = rgba(texel);
                if c.target.format == SurfaceFormat::Bgra8 {
                    dst.swap(0, 2);
                }
                let s = if texel.len() == 4 { src.map(|v| if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) }) } else { src };
                core::array::from_fn(|k| blend_lane(blend[usize::from(k == 3)], &s, &dst, k))
            } else {
                src
            };
            store_color(texel, c.target.format, out, c.mask);
            mem.write(va, texel).map_err(Fault3d::Mmu)?;
            texels += 1;
        }
        if let Some((va, z)) = depth_write {
            mem.write(va, &z.to_le_bytes()).map_err(Fault3d::Mmu)?;
            texels += 1;
        }
        Ok(texels)
    }

    /// The texel `handle` names at `uv`, as four f32.
    pub(crate) fn sample(&self, mem: &mut dyn Mock3dMem, textures: &mut Textures, handle: u32, uv: [f32; 2], level: TexLevel, reference: Option<f32>) -> Result<[u32; 4], Fault3d> {
        let (tic, tsc) = match textures.get(&handle) {
            Some(t) => *t,
            None => {
                let mut entry = |index: u32, a: u32, b: u32, c: u32, name: &str, bytes: usize| -> Result<[u32; 8], Fault3d> {
                    let pool = self.need_va(a, b, name)?;
                    if index > self.need(c, name)? {
                        return bad(format!("a sample through entry {index} of {name}, past its last"));
                    }
                    let mut raw = [0u8; 32];
                    mem.read(va_at(pool, u64::from(index) * bytes as u64)?, &mut raw).map_err(Fault3d::Mmu)?;
                    Ok(entry_words(&raw))
                };
                let tic = entry(handle & 0xF_FFFF, NVCE97_SET_TEX_HEADER_POOL_A, NVCE97_SET_TEX_HEADER_POOL_B, NVCE97_SET_TEX_HEADER_POOL_C, "the texture header pool", TIC_BYTES)?;
                let tsc = entry(handle >> 20, NVCE97_SET_TEX_SAMPLER_POOL_A, NVCE97_SET_TEX_SAMPLER_POOL_B, NVCE97_SET_TEX_SAMPLER_POOL_C, "the sampler pool", TSC_BYTES)?;
                let tic = Tic::decode(&tic).map_err(|e| Fault3d::Bad(format!("texture header {}: {e}", handle & 0xF_FFFF)))?;
                let tsc = Tsc::decode(&tsc).map_err(|e| Fault3d::Bad(format!("sampler {}: {e}", handle >> 20)))?;
                if tic.srgb {
                    return bad(format!("texture header {}: an sRGB texture, which this device does not model", handle & 0xF_FFFF));
                }
                textures.insert(handle, (tic, tsc));
                (tic, tsc)
            }
        };
        let (w, h) = (tic.width as f32, tic.height as f32);
        let minified = match level {
            TexLevel::Lod(l) => l > 0.0,
            TexLevel::Grad { dx, dy } => {
                let sq = |d: [f32; 2]| (d[0] * w) * (d[0] * w) + (d[1] * h) * (d[1] * h);
                sq(dx).max(sq(dy)) > 1.0
            }
        };
        let (x, y) = (uv[0] * w, uv[1] * h);
        let mut texel = |i: f32, j: f32| -> Result<[f32; 4], Fault3d> {
            let wrap = |v: f32, n: u32, mode: TscAddress| {
                let (v, n) = (v as i64, i64::from(n));
                match mode {
                    TscAddress::Wrap => Some(v.rem_euclid(n)),
                    TscAddress::Mirror => {
                        let m = v.rem_euclid(2 * n);
                        Some(if m >= n { 2 * n - 1 - m } else { m })
                    }
                    TscAddress::ClampToEdge => Some(v.clamp(0, n - 1)),
                    TscAddress::Border => (0..n).contains(&v).then_some(v),
                }
            };
            let compare = |r: f32, z: f32| [if r <= z { 1.0 } else { 0.0 }; 4];
            let (Some(i), Some(j)) = (wrap(i, tic.width, tsc.address[0]), wrap(j, tic.height, tsc.address[1])) else {
                return Ok(reference.map_or(tsc.border, |r| compare(r, tsc.border[0])));
            };
            let va = va_at(tic.ptr.0, tic.texel_offset(i as u32, j as u32))?;
            let mut raw = [0u8; 16];
            let texel = &mut raw[..tic.format.bytes_per_texel() as usize];
            mem.read(va, texel).map_err(Fault3d::Mmu)?;
            if tic.format == TicFormat::Depth32F {
                let z = f32::from_le_bytes(texel.try_into().unwrap());
                return Ok(reference.map_or([z; 4], |r| compare(r, z)));
            }
            if reference.is_some() {
                return bad("comparison sampling requires a depth TIC".into());
            }
            Ok(rgba(texel))
        };
        let rgba = match if minified { tsc.min } else { tsc.mag } {
            TscFilter::Point => texel(x.floor(), y.floor())?,
            TscFilter::Linear => {
                let (x, y) = (x - 0.5, y - 0.5);
                let (x0, y0) = (x.floor(), y.floor());
                let weight = |f: f32| (f * 256.0 + 0.5).floor() / 256.0;
                let (fx, fy) = (weight(x - x0), weight(y - y0));
                let (t00, t10, t01, t11) = (texel(x0, y0)?, texel(x0 + 1.0, y0)?, texel(x0, y0 + 1.0)?, texel(x0 + 1.0, y0 + 1.0)?);
                core::array::from_fn(|c| (t00[c] * (1.0 - fx) + t10[c] * fx) * (1.0 - fy) + (t01[c] * (1.0 - fx) + t11[c] * fx) * fy)
            }
        };
        Ok(tic.swizzle.map(|s| {
            match s {
                TicSource::Zero => 0.0f32,
                TicSource::One => 1.0,
                TicSource::R => rgba[0],
                TicSource::G => rgba[1],
                TicSource::B => rgba[2],
                TicSource::A => rgba[3],
            }
            .to_bits()
        }))
    }
}

/// One lane (R, G, B or A: `k`) of a blend `[operation, source factor, destination factor]`.
fn blend_lane(blend: [u32; 3], s: &[f32; 4], d: &[f32; 4], k: usize) -> f32 {
    let factor = |f: u32| match f {
        0x4000 => 0.0,
        0x4001 => 1.0,
        0x4300 => s[k],
        0x4301 => 1.0 - s[k],
        0x4302 => s[3],
        0x4303 => 1.0 - s[3],
        0x4304 => d[3],
        0x4305 => 1.0 - d[3],
        0x4306 => d[k],
        _ => 1.0 - d[k],
    };
    let (sv, dv) = (s[k] * factor(blend[1]), d[k] * factor(blend[2]));
    match blend[0] {
        0x8006 => sv + dv,
        0x8007 => s[k].min(d[k]),
        0x8008 => s[k].max(d[k]),
        0x800A => sv - dv,
        _ => dv - sv,
    }
}

/// The textures and samplers a draw has read from the pools, by handle.
pub(crate) type Textures = HashMap<u32, (Tic, Tsc)>;

/// Colour and alpha equations, each [operation, source factor, destination factor].
type BlendEquations = [[u32; 3]; 2];

struct Program {
    sph: Sph,
    sm: Sm,
}

struct ColorOut {
    target: Surface3d,
    mask: [bool; 4],
    blend: Option<BlendEquations>,
}

struct DepthState {
    target: Surface3d,
    /// The comparison, from `NEVER` (0) to `ALWAYS` (7).
    func: u32,
    write: bool,
}

struct DrawState {
    scale: [f32; 3],
    offset: [f32; 3],
    z_range: [f32; 2],
    clip: Rect,
    colors: Vec<ColorOut>,
    depth: Option<DepthState>,
    /// The winding that is culled: counter-clockwise on the screen, or clockwise.
    cull_ccw: Option<bool>,
    base_instance: u32,
}

/// A clip-space polygon (corners as their output words, the position first) cut to the half
/// space `z >= 0` (`far` false) or `z <= w`.
fn clip_polygon(poly: Vec<Vec<u32>>, far: bool) -> Vec<Vec<u32>> {
    let f = |v: &[u32], k: usize| f32::from_bits(v[k]);
    let dist = |v: &[u32]| if far { f(v, 3) - f(v, 2) } else { f(v, 2) };
    if poly.iter().all(|v| dist(v) >= 0.0) {
        return poly;
    }
    let mut out = Vec::with_capacity(poly.len() + 1);
    for (k, a) in poly.iter().enumerate() {
        let b = &poly[(k + 1) % poly.len()];
        let (da, db) = (dist(a), dist(b));
        if da >= 0.0 {
            out.push(a.clone());
        }
        if (da >= 0.0) != (db >= 0.0) {
            // From the corner inside toward the one outside, whichever way the edge runs.
            let (inside, outside, di, d_out) = if da >= 0.0 { (a, b, da, db) } else { (b, a, db, da) };
            let t = di / (di - d_out);
            out.push((0..inside.len()).map(|w| (f(inside, w) + t * (f(outside, w) - f(inside, w))).to_bits()).collect());
        }
    }
    out
}

/// A triangle in window space.
struct Tri<'a> {
    /// The corners in subpixel steps.
    x: [i64; 3],
    y: [i64; 3],
    /// Window depth and `1 / w` at the corners.
    z: [f32; 3],
    inv_w: [f32; 3],
    /// The corners' output words, and the first vertex's (what a constant input reads).
    words: [&'a [u32]; 3],
    flat: &'a [u32],
    /// `E_01(v2)`: twice the area, negative when the corners run counter-clockwise.
    area: i64,
}

impl<'a> Tri<'a> {
    /// None for a triangle that covers nothing: a corner at or behind the eye, a coordinate
    /// that is not a number, no area.
    fn new(st: &DrawState, corners: [&'a [u32]; 3], flat: &'a [u32]) -> Result<Option<Tri<'a>>, Fault3d> {
        let (mut x, mut y, mut z, mut inv_w) = ([0i64; 3], [0i64; 3], [0f32; 3], [0f32; 3]);
        for (k, c) in corners.iter().enumerate() {
            let [cx, cy, cz, cw] = [c[0], c[1], c[2], c[3]].map(f32::from_bits);
            if !(cw > 0.0) {
                return Ok(None);
            }
            inv_w[k] = 1.0 / cw;
            let window = [cx * inv_w[k] * st.scale[0] + st.offset[0], cy * inv_w[k] * st.scale[1] + st.offset[1], cz * inv_w[k] * st.scale[2] + st.offset[2]];
            if window.iter().any(|v| !v.is_finite()) {
                return Ok(None);
            }
            if window[0].abs() > GUARD_BAND || window[1].abs() > GUARD_BAND {
                return bad(format!("a corner at ({}, {}): further than {GUARD_BAND} pixels out, and no guard-band clip is modelled", window[0], window[1]));
            }
            x[k] = (window[0] * SUBPIXEL as f32).round_ties_even() as i64;
            y[k] = (window[1] * SUBPIXEL as f32).round_ties_even() as i64;
            z[k] = window[2];
        }
        let area = (x[1] - x[0]) * (y[2] - y[0]) - (y[1] - y[0]) * (x[2] - x[0]);
        Ok((area != 0).then_some(Tri { x, y, z, inv_w, words: corners, flat, area }))
    }

    /// `E_ab` at the centre of pixel (`px`, `py`).
    fn edge(&self, a: usize, b: usize, px: i64, py: i64) -> i64 {
        let (cx, cy) = (px * SUBPIXEL + SUBPIXEL / 2, py * SUBPIXEL + SUBPIXEL / 2);
        (self.x[b] - self.x[a]) * (cy - self.y[a]) - (self.y[b] - self.y[a]) * (cx - self.x[a])
    }

    fn covers(&self, px: i64, py: i64) -> bool {
        // Oriented so the inside is positive.
        let s = self.area.signum();
        [(1, 2), (2, 0), (0, 1)].into_iter().all(|(a, b)| {
            let e = s * self.edge(a, b, px, py);
            let (dx, dy) = (s * (self.x[b] - self.x[a]), s * (self.y[b] - self.y[a]));
            e > 0 || (e == 0 && (dy < 0 || (dy == 0 && dx > 0)))
        })
    }

    /// The plane through corner values `a` at the centre of pixel (`px`, `py`).
    fn at(&self, px: i64, py: i64, a: [f32; 3]) -> f32 {
        let area = self.area as f32;
        let (b1, b2) = (self.edge(2, 0, px, py) as f32 / area, self.edge(0, 1, px, py) as f32 / area);
        (a[0] + b1 * (a[1] - a[0])) + b2 * (a[2] - a[0])
    }
}

/// The vertex stage's attributes for one vertex.
struct VertexEnv<'a> {
    m: &'a Mock3d,
    mem: &'a mut dyn Mock3dMem,
    sph: &'a Sph,
    textures: &'a mut Textures,
    vertex: u32,
    instance: u32,
    base_instance: u32,
    out: Vec<u32>,
    insts: u64,
}

impl Exec for VertexEnv<'_> {
    fn read(&mut self, va: u64, dst: &mut [u8]) -> Result<(), Fault3d> {
        self.mem.read(va, dst).map_err(Fault3d::Mmu)
    }
    fn write(&mut self, va: u64, src: &[u8]) -> Result<(), Fault3d> {
        self.mem.write(va, src).map_err(Fault3d::Mmu)
    }
    fn ran(&mut self) {
        self.insts += 1;
    }
    fn attr_load(&mut self, _lane: u32, addr: u16) -> Result<u32, Fault3d> {
        if !self.sph.vertex_input(addr) {
            return bad(format!("ALD of a[{addr:#x}], which the vertex program's header does not declare"));
        }
        match addr {
            ATTR_INSTANCE_ID => return Ok(self.instance),
            ATTR_VERTEX_ID => return Ok(self.vertex),
            ATTR_GENERIC..ATTR_GENERIC_END => {}
            _ => return bad(format!("ALD of a[{addr:#x}]: not an input this device models")),
        }
        let (m, n, lane) = (self.m, u32::from(addr - ATTR_GENERIC) / 16, u32::from(addr % 16) / 4);
        let word = m.need(nvce97_set_vertex_attribute_a(n), "SET_VERTEX_ATTRIBUTE_A")?;
        let lanes = match word >> NVCE97_VERTEX_ATTRIBUTE_WIDTHS_SHIFT & 0x3F {
            _ if word & NVCE97_VERTEX_ATTRIBUTE_SOURCE_INACTIVE != 0 => 0,
            NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32 => 1,
            NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32 => 2,
            NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32_B32 => 3,
            NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32_B32_A32 => 4,
            v => return bad(format!("vertex attribute {n} of component widths {v:#x}: 32-bit lanes only")),
        };
        if lane >= lanes {
            // What the attribute does not hold: 0, 0, 0, 1.
            return Ok(if lane == 3 { 1f32.to_bits() } else { 0 });
        }
        if word >> NVCE97_VERTEX_ATTRIBUTE_TYPE_SHIFT & 7 != NVCE97_VERTEX_ATTRIBUTE_TYPE_NUM_FLOAT {
            return bad(format!("vertex attribute {n} of numerical type {}: float only", word >> NVCE97_VERTEX_ATTRIBUTE_TYPE_SHIFT & 7));
        }
        let (stream, offset) = (word & 0x1F, word >> NVCE97_VERTEX_ATTRIBUTE_OFFSET_SHIFT & 0x3FFF);
        let format = m.need(nvce97_set_vertex_stream_a_format(stream), "SET_VERTEX_STREAM_A_FORMAT")?;
        if format & NVCE97_VERTEX_STREAM_FORMAT_ENABLE == 0 {
            return bad(format!("vertex attribute {n} reads stream {stream}, which is not enabled"));
        }
        let base = m.need_va(nvce97_set_vertex_stream_a_location_a(stream), nvce97_set_vertex_stream_a_location_b(stream), "SET_VERTEX_STREAM_A_LOCATION")?;
        let size = m.need_va(nvce97_set_vertex_stream_size_a(stream), nvce97_set_vertex_stream_size_b(stream), "SET_VERTEX_STREAM_SIZE")?;
        let element = if m.need(nvce97_set_vertex_stream_instance_a(stream), "SET_VERTEX_STREAM_INSTANCE_A")? & 1 != 0 {
            let every = m.need(nvce97_set_vertex_stream_a_frequency(stream), "SET_VERTEX_STREAM_A_FREQUENCY")?;
            if every != 1 {
                return bad(format!("stream {stream} stepped every {every} instances: every instance only"));
            }
            self.base_instance.wrapping_add(self.instance)
        } else {
            self.vertex
        };
        let at = u64::from(element) * u64::from(format & NVCE97_VERTEX_STREAM_MAX_STRIDE) + u64::from(offset) + 4 * u64::from(lane);
        if at + 4 > size {
            return bad(format!("element {element} of vertex stream {stream}: byte {at} of its {size}"));
        }
        let mut b = [0u8; 4];
        self.mem.read(va_at(base, at)?, &mut b).map_err(Fault3d::Mmu)?;
        Ok(u32::from_le_bytes(b))
    }
    fn attr_store(&mut self, _lane: u32, addr: u16, value: u32) -> Result<(), Fault3d> {
        if !self.sph.vertex_output(addr) || !(ATTR_POSITION..ATTR_GENERIC_END).contains(&addr) {
            return bad(format!("AST of a[{addr:#x}], which the vertex program's header does not declare"));
        }
        self.out[usize::from(addr - ATTR_POSITION) / 4] = value;
        Ok(())
    }
    fn sample(&mut self, handle: u32, uv: [f32; 2], level: TexLevel, reference: Option<f32>) -> Result<[u32; 4], Fault3d> {
        self.m.sample(self.mem, self.textures, handle, uv, level, reference)
    }
}

/// The pixel stage's inputs for one 2x2 quad of a triangle.
struct FragmentEnv<'a> {
    m: &'a Mock3d,
    mem: &'a mut dyn Mock3dMem,
    sph: &'a Sph,
    textures: &'a mut Textures,
    tri: &'a Tri<'a>,
    /// The quad's upper left pixel.
    qx: i64,
    qy: i64,
    killed: [bool; 4],
    insts: u64,
}

impl Exec for FragmentEnv<'_> {
    fn read(&mut self, va: u64, dst: &mut [u8]) -> Result<(), Fault3d> {
        self.mem.read(va, dst).map_err(Fault3d::Mmu)
    }
    fn write(&mut self, va: u64, src: &[u8]) -> Result<(), Fault3d> {
        self.mem.write(va, src).map_err(Fault3d::Mmu)
    }
    fn ran(&mut self) {
        self.insts += 1;
    }
    fn quad(&self) -> bool {
        true
    }
    fn interpolate(&mut self, lane: u32, addr: u16, mode: IpaMode) -> Result<u32, Fault3d> {
        let (t, px, py) = (self.tri, self.qx + i64::from(lane & 1), self.qy + i64::from(lane >> 1 & 1));
        let word = |k: usize| f32::from_bits(t.words[k][usize::from(addr - ATTR_POSITION) / 4]);
        let value = match (addr, mode) {
            (_, IpaMode::State) => return bad(format!("IPA.STATE of a[{addr:#x}]: not modelled")),
            (0x70..=0x7C, _) if !self.sph.pixel_reads_position(addr) || mode != IpaMode::Pass => {
                return bad(format!("IPA.{mode:?} of position word a[{addr:#x}]: the pixel program's header does not declare it, or it is not interpolated"));
            }
            (0x70, _) => px as f32 + 0.5,
            (0x74, _) => py as f32 + 0.5,
            (0x78, _) => t.at(px, py, t.z),
            (0x7C, _) => t.at(px, py, t.inv_w),
            (ATTR_GENERIC..ATTR_GENERIC_END, _) => match (self.sph.pixel_input(addr), mode) {
                (None, _) => return bad(format!("IPA of a[{addr:#x}], which the pixel program's header does not declare")),
                // The first vertex's word as it is: a constant input need not be a float.
                (Some(Interp::Flat), _) => return Ok(t.flat[usize::from(addr - ATTR_POSITION) / 4]),
                (Some(_), IpaMode::Constant) => return bad(format!("IPA.CONSTANT of a[{addr:#x}], which the pixel program's header interpolates")),
                (Some(Interp::ScreenLinear), _) => t.at(px, py, [word(0), word(1), word(2)]),
                (Some(Interp::Perspective), _) => t.at(px, py, [word(0) * t.inv_w[0], word(1) * t.inv_w[1], word(2) * t.inv_w[2]]),
            },
            _ => return bad(format!("IPA of a[{addr:#x}]: not an input this device models")),
        };
        Ok(value.to_bits())
    }
    fn sample(&mut self, handle: u32, uv: [f32; 2], level: TexLevel, reference: Option<f32>) -> Result<[u32; 4], Fault3d> {
        self.m.sample(self.mem, self.textures, handle, uv, level, reference)
    }
    fn kill(&mut self, lane: u32) -> Result<(), Fault3d> {
        if !self.sph.kills() {
            return bad("KILL in a pixel program whose header says it kills nothing".into());
        }
        self.killed[(lane & 3) as usize] = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{bad, Fault3d, Mock3d, Mock3dMem, OUT_WORDS};
    use crate::eng3d::{Blend, BlendFactor, BlendOp, Compare, Cull, Push3d, RasterState, Stage, StageCode, VertexStream};
    use crate::mock_hw::{run_thread, Exec, Sm, TState, Thread, MOCK_STEP_BUDGET};
    use makepad_os_nv_sass::isa::{ATTR_GENERIC, ATTR_GENERIC_END, ATTR_POSITION};
    use makepad_os_nv_sass::sph::SPH_BYTES;
    use crate::gfx_bin::tests::{file_of, inst, patched, refix, splash_draw_binary, QUADS};
    use crate::gfx_bin::{block, NvDrawBinary};
    use crate::mock_hw::MockStats;
    use crate::pushbuf::PushBuf;
    use crate::surface::{Surface3d, SurfaceFormat, DEPTH_GOB_HEIGHT_LOG2};
    use crate::tic::{entry_bytes, handle, Tic, Tsc, TscAddress, TscFilter};
    use crate::transport::SimNvTransport;
    use crate::{GpuPtr, NvConfig, NvDevice, NvError};
    use makepad_os_nv_sass::isa::{disasm, isa_for, Inst, MemWidth, Opc, SassWord, Src};
    use makepad_os_nv_sass::SassArch;
    use makepad_shader::makepad_live_id::LiveId;

    fn read(dev: &mut NvDevice<SimNvTransport>, ptr: GpuPtr, n: u64) -> Vec<u8> {
        let mut v = vec![0u8; n as usize];
        dev.dma_d2h(&mut v, ptr).unwrap();
        v
    }

    fn raster(w: u32, h: u32, scissor: Option<[u32; 4]>) -> RasterState {
        RasterState { viewport: [0.0, 0.0, w as f32, h as f32], scissor, cull: Cull::None, depth_test: false, depth_write: false, depth_func: Compare::Always, blend: None, color_mask: 0xF }
    }

    // --- Draws: a scene through the driver's encoder onto the mock, and what came out ---

    /// One draw of a shader's container: its vertices, instance records, uniforms and
    /// textures, onto a cleared `w x h` RGBA target.
    struct Scene {
        bin: NvDrawBinary,
        w: u32,
        h: u32,
        /// The vertices, each as the container packs one; three vertices a triangle.
        geom: Vec<u8>,
        /// The instance records, from record 0.
        inst: Vec<u8>,
        first_instance: u32,
        instances: u32,
        uniforms: Vec<(LiveId, Vec<u32>)>,
        /// Name, width, height and tight RGBA bytes.
        textures: Vec<(LiveId, u32, u32, Vec<u8>)>,
        blend: Option<Blend>,
        cull: Cull,
        clear: [f32; 4],
        /// A depth target cleared to this, tested with `Less` and written.
        depth: Option<f32>,
        /// An indexed draw: the index buffer's indices, whether they are 32-bit (else 16-bit)
        /// and the first one drawn; every index from there on is.
        indices: Option<(Vec<u32>, bool, u32)>,
        /// Not in the gate's file: scissor 0 in top-left pixels; the draws as runs of
        /// (first instance, instances), one draw a run (none: the one run of
        /// `first_instance`, `instances`); a target of four f32 a texel (`RF32_GF32_BF32_AF32`)
        /// and textures of four f32 a texel (`textures` holds their bytes, 16 a texel).
        scissor: Option<[u32; 4]>,
        runs: Vec<(u32, u32)>,
        float_target: bool,
        float_textures: bool,
    }

    impl Scene {
        fn new(bin: NvDrawBinary, w: u32, h: u32) -> Scene {
            Scene { bin, w, h, geom: Vec::new(), inst: Vec::new(), first_instance: 0, instances: 1, uniforms: Vec::new(), textures: Vec::new(), blend: None, cull: Cull::None, clear: [0.0; 4], depth: None, indices: None, scissor: None, runs: Vec::new(), float_target: false, float_textures: false }
        }

        /// Adds a vertex from its named fields.
        fn vertex(&mut self, fields: &[(&str, &[f32])]) {
            let fields: Vec<(LiveId, &[f32])> = fields.iter().map(|(n, v)| (LiveId::from_str(n), *v)).collect();
            self.geom.extend(self.bin.pack_vertex(&fields).unwrap());
        }

        /// Adds an instance record from its named fields.
        fn instance(&mut self, fields: &[(&str, &[f32])]) {
            let fields: Vec<(LiveId, &[f32])> = fields.iter().map(|(n, v)| (LiveId::from_str(n), *v)).collect();
            self.inst.extend(self.bin.pack_instance(&fields).unwrap());
        }

        fn vertices(&self) -> u32 {
            self.geom.len() as u32 / self.bin.geometry_stride()
        }

        /// The scene as the file the KVM gate's guest draws from (`MAKEPAD_S6B_EMIT_DIR`),
        /// with the frame it must get:
        ///
        /// ```text
        /// 0  "S6BSCENE"   8  u32 width, height, vertices, instances, first instance,
        ///                    blend (0 none, 1 premultiplied over)
        /// 32 clear colour (4 f32)   48  u32 vertex bytes, instance bytes, uniforms, textures
        /// 64 vertices, instance records, uniforms (name u64, words u32, the words),
        ///    textures (name u64, width u32, height u32, RGBA bytes), the frame (RGBA bytes)
        /// ```
        fn file(&self, want: &[u8]) -> Vec<u8> {
            let mut b = b"S6BSCENE".to_vec();
            let blend = match self.blend {
                None => 0,
                Some(Blend::PREMUL_OVER) => 1,
                Some(other) => panic!("the gate's scenes blend premultiplied over or not at all, not {other:?}"),
            };
            for v in [self.w, self.h, self.vertices(), self.instances, self.first_instance, blend] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            self.clear.iter().for_each(|v| b.extend_from_slice(&v.to_le_bytes()));
            for v in [self.geom.len(), self.inst.len(), self.uniforms.len(), self.textures.len()] {
                b.extend_from_slice(&(v as u32).to_le_bytes());
            }
            b.extend_from_slice(&self.geom);
            b.extend_from_slice(&self.inst);
            for (name, words) in &self.uniforms {
                b.extend_from_slice(&name.0.to_le_bytes());
                b.extend_from_slice(&(words.len() as u32).to_le_bytes());
                words.iter().for_each(|w| b.extend_from_slice(&w.to_le_bytes()));
            }
            for (name, w, h, rgba) in &self.textures {
                b.extend_from_slice(&name.0.to_le_bytes());
                b.extend_from_slice(&w.to_le_bytes());
                b.extend_from_slice(&h.to_le_bytes());
                b.extend_from_slice(rgba);
            }
            b.extend_from_slice(want);
            b
        }

        /// Writes the container and the scene file where the KVM gate asked for them.
        fn emit(&self, name: &str, want: &[u8]) {
            if let Some(dir) = std::env::var_os("MAKEPAD_S6B_EMIT_DIR") {
                let dir = std::path::PathBuf::from(dir);
                std::fs::write(dir.join(format!("{name}.gfx")), self.bin.encode().unwrap()).unwrap();
                std::fs::write(dir.join(format!("{name}.scene")), self.file(want)).unwrap();
            }
        }
    }

    /// The colour target as tight RGBA rows, and the depth target row by row.
    struct Frame {
        rgba: Vec<u8>,
        depth: Vec<f32>,
        stats: MockStats,
    }

    /// Scene buffers use linear allocations, images use the surface heap.
    struct SceneVram(Vec<GpuPtr>);

    impl SceneVram {
        fn put(&mut self, dev: &mut NvDevice<SimNvTransport>, bytes: &[u8]) -> Result<GpuPtr, NvError> {
            let at = dev.alloc_vram(bytes.len() as u64, 4096)?;
            self.0.push(at);
            dev.dma_h2d(at, bytes)?;
            Ok(at)
        }

        fn image(&mut self, dev: &mut NvDevice<SimNvTransport>, w: u32, h: u32, format: SurfaceFormat) -> Result<Surface3d, NvError> {
            let at = dev.alloc_surface_vram(Surface3d::blocklinear_bytes(w, h, format), 4096)?;
            self.0.push(at);
            if format.is_depth() {
                Surface3d::depth(at, w, h, DEPTH_GOB_HEIGHT_LOG2)
            } else {
                Surface3d::color_blocklinear(at, w, h, format)
            }
        }

        fn texture(&mut self, dev: &mut NvDevice<SimNvTransport>, w: u32, h: u32, format: SurfaceFormat, data: &[u8]) -> Result<Tic, NvError> {
            let stride = w * format.bytes_per_texel();
            assert_eq!(data.len(), stride as usize * h as usize);
            let image = self.image(dev, w, h, format)?;
            let staging = self.put(dev, data)?;
            let mut pb = PushBuf::new();
            crate::ce::ce_memset32(&mut pb, image.ptr.0, 0xEEEE_EEEE, (image.byte_len() / 4) as u32);
            crate::ce::ce_copy_pitch_to_bl(&mut pb, crate::ce::BlockLinearCopy::image(&image, staging.0, stride)?);
            let fence = dev.submit(pb)?;
            dev.wait_fence(fence, 5000)?;
            Ok(Tic::from_surface(&image))
        }

        fn free(self, dev: &mut NvDevice<SimNvTransport>) -> Result<(), NvError> {
            for at in self.0 {
                dev.free_vram(at)?;
            }
            Ok(())
        }
    }

    fn read_color(dev: &mut NvDevice<SimNvTransport>, color: &Surface3d) -> Vec<u8> {
        let pixels = read(dev, color.ptr, color.byte_len());
        let bpp = color.format.bytes_per_texel() as usize;
        let mut tight = Vec::with_capacity(color.w as usize * color.h as usize * bpp);
        for y in 0..color.h {
            for x in 0..color.w {
                tight.extend_from_slice(&pixels[color.texel_offset(x, y) as usize..][..bpp]);
            }
        }
        tight
    }

    /// Uploads the scene, draws it with `Push3d` and reads the targets back. Everything it
    /// allocated is freed again.
    fn render(tx: &SimNvTransport, dev: &mut NvDevice<SimNvTransport>, s: &Scene) -> Result<Frame, NvError> {
        dev.ensure_3d()?;
        let mut vram = SceneVram(Vec::new());
        let bin = &s.bin;
        let (vs, fs) = (vram.put(dev, &bin.vertex.image())?, vram.put(dev, &bin.fragment.image())?);
        let mut streams = vec![VertexStream { ptr: vram.put(dev, &s.geom)?, len: s.geom.len() as u64, stride: bin.geometry_stride(), per_instance: false }];
        if bin.instance_words != 0 {
            streams.push(VertexStream { ptr: vram.put(dev, &s.inst)?, len: s.inst.len() as u64, stride: bin.instance_stride(), per_instance: true });
        }
        // One header per texture, one sampler per handle. Pad rows with bytes no texel has.
        let (mut tic, mut tsc, mut handles) = (Vec::new(), Vec::new(), Vec::new());
        for (k, (name, tw, th, rgba)) in s.textures.iter().enumerate() {
            let format = if bin.texture(*name).is_some_and(|t| t.compare) {
                SurfaceFormat::Depth32F
            } else if s.float_textures {
                SurfaceFormat::Rgba32F
            } else {
                SurfaceFormat::Rgba8
            };
            let view = vram.texture(dev, *tw, *th, format, rgba)?;
            tic.extend_from_slice(&entry_bytes(&view.encode()?));
            bin.bind_texture(*name, k as u32, &mut tsc, &mut handles)?;
        }
        let uniforms: Vec<(LiveId, &[u32])> = s.uniforms.iter().map(|(n, w)| (*n, w.as_slice())).collect();
        let mut bank = bin.pack_cbuf0(&uniforms, &handles)?;
        // The sizes of the textures the programs read the size of, as `hal_nv` packs them.
        for (name, tw, th, _) in &s.textures {
            if let Some(at) = bin.texture(*name).and_then(|t| t.size_offset) {
                bank[at as usize..][..8].copy_from_slice(&[(*tw as f32).to_le_bytes(), (*th as f32).to_le_bytes()].concat());
            }
        }

        let format = if s.float_target { SurfaceFormat::Rgba32F } else { SurfaceFormat::Rgba8 };
        let color = vram.image(dev, s.w, s.h, format)?;
        let depth = match s.depth {
            Some(_) => Some(vram.image(dev, s.w, s.h, SurfaceFormat::Depth32F)?),
            None => None,
        };
        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.set_targets(&[&color], depth.as_ref());
        if let Some(rect) = s.scissor {
            p.set_clear_rect(rect);
        }
        p.set_raster(&RasterState { cull: s.cull, depth_test: depth.is_some(), depth_write: depth.is_some(), depth_func: Compare::Less, blend: s.blend, ..raster(s.w, s.h, s.scissor) });
        p.clear(Some((0, s.clear)), s.depth);
        p.set_streams(&streams, &bin.vertex_attrs());
        if !bank.is_empty() {
            let at = vram.put(dev, &bank)?;
            p.set_cbuf0(Stage::Vertex, at, bank.len() as u32);
            p.set_cbuf0(Stage::Fragment, at, bank.len() as u32);
        } else {
            p.unbind_cbuf0(Stage::Vertex);
            p.unbind_cbuf0(Stage::Fragment);
        }
        if !tic.is_empty() {
            let (tic_at, tsc_at) = (vram.put(dev, &tic)?, vram.put(dev, &tsc)?);
            p.set_pools(tic_at, s.textures.len() as u32, tsc_at, handles.len() as u32);
        }
        p.set_programs(&StageCode { addr: vs, reg_count: u32::from(bin.vertex.reg_count) }, &StageCode { addr: fs, reg_count: u32::from(bin.fragment.reg_count) });
        let one = [(s.first_instance, s.instances)];
        let runs = if s.runs.is_empty() { &one[..] } else { &s.runs[..] };
        if let Some((indices, wide, _)) = &s.indices {
            let bytes: Vec<u8> = indices.iter().flat_map(|&i| if *wide { i.to_le_bytes().to_vec() } else { (i as u16).to_le_bytes().to_vec() }).collect();
            let at = vram.put(dev, &bytes)?;
            p.set_index_buffer(at, bytes.len() as u64, *wide);
        }
        for &(first_instance, instances) in runs {
            match &s.indices {
                Some((indices, wide, first)) => p.draw_indexed(*first, indices.len() as u32 - first, *wide, first_instance, instances),
                None => p.draw(0, s.vertices(), first_instance, instances),
            }
        }
        let before = tx.with_hw(|hw, _| hw.stats);
        let f = dev.submit_3d(&pb)?;
        dev.wait_fence(f, 5000)?;
        let after = tx.with_hw(|hw, _| hw.stats);
        let stats = MockStats { draws_3d: after.draws_3d - before.draws_3d, fragments_3d: after.fragments_3d - before.fragments_3d, texels_3d: after.texels_3d - before.texels_3d, ..MockStats::default() };

        let rgba = read_color(dev, &color);
        let depth = match &depth {
            Some(d) => {
                let z = read(dev, d.ptr, d.byte_len());
                (0..s.h).flat_map(|y| (0..s.w).map(move |x| (x, y))).map(|(x, y)| f32::from_le_bytes(z[d.texel_offset(x, y) as usize..][..4].try_into().unwrap())).collect()
            }
            None => Vec::new(),
        };
        vram.free(dev)?;
        Ok(Frame { rgba, depth, stats })
    }

    fn boot(tx: &SimNvTransport) -> NvDevice<'_, SimNvTransport> {
        NvDevice::probe_and_boot_with(tx, None, NvConfig::mock()).unwrap()
    }

    /// A float as the byte an 8-bit target stores.
    fn un8(v: f32) -> u8 {
        (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
    }

    /// Premultiplied source over a stored texel.
    fn over(dst: [u8; 4], src: [f32; 4]) -> [u8; 4] {
        let s = src.map(|v| v.clamp(0.0, 1.0));
        core::array::from_fn(|k| un8(s[k] * 1.0 + f32::from(dst[k]) / 255.0 * (1.0 - s[3])))
    }

    /// Clip coordinates of the window position (`x`, `y`) in pixels, for w = 1: clip y = +1
    /// is the top row.
    fn to_clip(x: f32, y: f32, w: u32, h: u32) -> [f32; 2] {
        [x / (w as f32 * 0.5) - 1.0, 1.0 - y / (h as f32 * 0.5)]
    }

    fn texel(rgba: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        rgba[4 * (y * w + x) as usize..][..4].try_into().unwrap()
    }

    /// Two frames are the same bytes; if not, says where they first differ and how often.
    fn assert_same(got: &[u8], want: &[u8], w: u32, what: &str) {
        assert_eq!(got.len(), want.len(), "{what}: the frames' sizes");
        let differ: Vec<usize> = (0..got.len() / 4).filter(|&at| got[4 * at..4 * at + 4] != want[4 * at..4 * at + 4]).collect();
        if let Some(&at) = differ.first() {
            let (x, y) = (at as u32 % w, at as u32 / w);
            panic!("{what}: {} pixels differ, the first at ({x}, {y}): {:?}, not {:?}", differ.len(), texel(got, w, x, y), texel(want, w, x, y));
        }
    }

    /// A unit quad as two triangles sharing its diagonal.
    const UNIT_QUAD: [[f32; 2]; 6] = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 0.0], [1.0, 1.0], [0.0, 1.0]];

    #[test]
    fn mock3d_triangle_fill_rule_shared_edge_no_double_hit() {
        // Positions straight from the vertex buffer, one colour, added to the target: a pixel
        // drawn once holds 64, one drawn twice would hold 128.
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                vertex: fn() { self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0) }
                fragment: fn() { self.pixel = vec4f(0.25, 0.25, 0.25, 0.25) }
            }"#,
        )
        .unwrap();
        assert_eq!((bin.geometry_words, bin.instance_words, bin.cbuf0_bytes), (2, 0, 0));
        let (w, h) = (64u32, 64u32);
        let mut s = Scene::new(bin, w, h);
        let add = Blend { color_op: BlendOp::Add, src_color: BlendFactor::One, dst_color: BlendFactor::One, alpha_op: BlendOp::Add, src_alpha: BlendFactor::One, dst_alpha: BlendFactor::One };
        s.blend = Some(add);
        let mut tri = |p: [(f32, f32); 3]| p.iter().for_each(|&(x, y)| s.vertex(&[("geom", &to_clip(x, y, w, h))]));
        // (a) A skewed quad at awkward subpixel positions, split along A-C; the second
        // triangle runs the other way round.
        let skew = [(3.25, 2.5), (28.75, 5.125), (26.5, 30.0), (5.0, 27.375)];
        tri([skew[0], skew[1], skew[2]]);
        tri([skew[0], skew[3], skew[2]]);
        // (b) A square whose edges and diagonal all pass through pixel centres.
        let (tl, tr, br, bl) = ((36.5, 4.5), (52.5, 4.5), (52.5, 20.5), (36.5, 20.5));
        tri([tl, tr, br]);
        tri([tl, bl, br]);
        // (c) A rectangle with every edge on pixel centres.
        tri([(4.5, 40.5), (12.5, 40.5), (12.5, 45.5)]);
        tri([(4.5, 40.5), (12.5, 45.5), (4.5, 45.5)]);
        // (d) A fan of six around a pixel centre; two of its spokes run along a row of centres.
        let hub = (44.5, 44.5);
        let rim = [(54.5, 44.5), (49.5, 53.125), (39.5, 53.125), (34.5, 44.5), (39.5, 35.875), (49.5, 35.875)];
        for k in 0..6 {
            tri([hub, rim[k], rim[(k + 1) % 6]]);
        }
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        let frame = render(&tx, &mut dev, &s).unwrap();

        // Where a pixel centre lies against a convex polygon given clockwise on the screen:
        // 1 strictly inside, -1 strictly outside, 0 on its outline. In 1/256 pixel integers.
        let side = |poly: &[(f32, f32)], px: u32, py: u32| {
            let fixed = |v: f32| (v * 256.0) as i64;
            let (cx, cy) = (i64::from(px) * 256 + 128, i64::from(py) * 256 + 128);
            let cross: Vec<i64> = (0..poly.len())
                .map(|k| {
                    let (a, b) = (poly[k], poly[(k + 1) % poly.len()]);
                    (fixed(b.0) - fixed(a.0)) * (cy - fixed(a.1)) - (fixed(b.1) - fixed(a.1)) * (cx - fixed(a.0))
                })
                .collect();
            if cross.iter().all(|&c| c > 0) {
                1
            } else if cross.iter().any(|&c| c < 0) {
                -1
            } else {
                0
            }
        };
        let mut hits = 0u64;
        for py in 0..h {
            for px in 0..w {
                let t = texel(&frame.rgba, w, px, py);
                assert!(t == [0; 4] || t == [64; 4], "pixel ({px}, {py}) holds {t:?}: drawn more than once, or not whole");
                let hit = t == [64; 4];
                hits += u64::from(hit);
                // (b) and (c) exactly: a centre on a left or top edge is in, on a right or
                // bottom edge out, and the centres on the shared diagonal are drawn once.
                let in_b = (36..52).contains(&px) && (4..20).contains(&py);
                let in_c = (4..12).contains(&px) && (40..45).contains(&py);
                let poly = [&skew[..], &rim[..]].map(|p| side(p, px, py));
                let want = if in_b || in_c || poly.contains(&1) {
                    Some(true)
                } else if poly.contains(&0) {
                    None
                } else {
                    Some(false)
                };
                if let Some(want) = want {
                    assert_eq!(hit, want, "pixel ({px}, {py}): inside a shape is drawn exactly once, outside all of them never");
                }
            }
        }
        assert_eq!(texel(&frame.rgba, w, 44, 44), [64; 4], "the fan's hub, a corner of six triangles, belongs to one");
        assert!(hits > 256 + 40 + 500, "{hits} pixels drawn");
        assert_eq!((frame.stats.draws_3d, frame.stats.fragments_3d, frame.stats.texels_3d), (1, hits, u64::from(w * h) + hits), "one fragment and one texel a covered pixel, after the clear's");

        // Culling goes by the winding as seen on the screen: with counter-clockwise the front
        // and the back dropped, the square keeps its second triangle alone, the diagonal's
        // centres (a right edge of that triangle) with the first.
        s.cull = Cull::Back;
        let culled = render(&tx, &mut dev, &s).unwrap();
        for py in 4..20 {
            for px in 36..52 {
                assert_eq!(texel(&culled.rgba, w, px, py) == [64; 4], px - 36 < py - 4, "pixel ({px}, {py}) of the square with its clockwise half culled");
            }
        }
    }

    /// `a * b` rounded toward zero, which is how a pixel program multiplies a perspective
    /// input by its w.
    fn mul_toward_zero(a: f32, b: f32) -> f32 {
        let exact = f64::from(a) * f64::from(b);
        let r = exact as f32;
        if f64::from(r).abs() > exact.abs() {
            f32::from_bits(r.to_bits() - 1)
        } else {
            r
        }
    }

    /// The module's rules written out again, pixel by pixel, for vertices of a clip position
    /// and two perspective lanes shaded as (lane 0, lane 1, 0.25, 1): what a `w x h` target
    /// cleared to zero holds after the triangles, and the depth target when there is one
    /// (`Less`, written).
    fn reference(verts: &[[f32; 6]], w: u32, h: u32, depth: Option<&mut [f32]>) -> Vec<u8> {
        reference_cmp(verts, w, h, depth, false)
    }

    /// `reference` with the depth test named: `Less`, or with `or_equal` `LessEqual`.
    fn reference_cmp(verts: &[[f32; 6]], w: u32, h: u32, mut depth: Option<&mut [f32]>, or_equal: bool) -> Vec<u8> {
        let mut img = vec![0u8; (4 * w * h) as usize];
        let (sx, sy) = (w as f32 * 0.5, h as f32 * 0.5);
        for tri in verts.chunks_exact(3) {
            // Against z >= 0, then z <= w: a crossing is cut from its inside end.
            let mut poly = tri.to_vec();
            for far in [false, true] {
                let dist = |v: &[f32; 6]| if far { v[3] - v[2] } else { v[2] };
                let mut cut = Vec::new();
                for k in 0..poly.len() {
                    let (a, b) = (poly[k], poly[(k + 1) % poly.len()]);
                    let (da, db) = (dist(&a), dist(&b));
                    if da >= 0.0 {
                        cut.push(a);
                    }
                    if (da >= 0.0) != (db >= 0.0) {
                        let (i, o, di, d_out) = if da >= 0.0 { (a, b, da, db) } else { (b, a, db, da) };
                        let t = di / (di - d_out);
                        cut.push(core::array::from_fn(|n| i[n] + t * (o[n] - i[n])));
                    }
                }
                poly = cut;
            }
            for k in 1..poly.len().saturating_sub(1) {
                let c = [poly[0], poly[k], poly[k + 1]];
                let iw = c.map(|v| 1.0 / v[3]);
                // The viewport's y scale is -h / 2: clip y = +1 is the top row.
                let win: [[f32; 3]; 3] = core::array::from_fn(|i| [c[i][0] * iw[i] * sx + sx, sy - c[i][1] * iw[i] * sy, c[i][2] * iw[i]]);
                let fx = win.map(|p| (p[0] * 256.0).round_ties_even() as i64);
                let fy = win.map(|p| (p[1] * 256.0).round_ties_even() as i64);
                let edge = |a: usize, b: usize, cx: i64, cy: i64| (fx[b] - fx[a]) * (cy - fy[a]) - (fy[b] - fy[a]) * (cx - fx[a]);
                let area = edge(0, 1, fx[2], fy[2]);
                if area == 0 {
                    continue;
                }
                let s = area.signum();
                for py in 0..h {
                    for px in 0..w {
                        let (cx, cy) = (i64::from(px) * 256 + 128, i64::from(py) * 256 + 128);
                        let inside = [(1, 2), (2, 0), (0, 1)].into_iter().all(|(a, b)| {
                            let (e, dx, dy) = (s * edge(a, b, cx, cy), s * (fx[b] - fx[a]), s * (fy[b] - fy[a]));
                            e > 0 || (e == 0 && (dy < 0 || (dy == 0 && dx > 0)))
                        });
                        if !inside {
                            continue;
                        }
                        let (b1, b2) = (edge(2, 0, cx, cy) as f32 / area as f32, edge(0, 1, cx, cy) as f32 / area as f32);
                        let plane = |a: [f32; 3]| (a[0] + b1 * (a[1] - a[0])) + b2 * (a[2] - a[0]);
                        let at = (py * w + px) as usize;
                        if let Some(d) = depth.as_deref_mut() {
                            let z = plane([win[0][2], win[1][2], win[2][2]]).clamp(0.0, 1.0);
                            if !(z < d[at] || (or_equal && z == d[at])) {
                                continue;
                            }
                            d[at] = z;
                        }
                        let frag_w = 1.0 / plane(iw);
                        let lane = |n: usize| mul_toward_zero(plane([c[0][n] * iw[0], c[1][n] * iw[1], c[2][n] * iw[2]]), frag_w);
                        img[4 * at..4 * at + 4].copy_from_slice(&[un8(lane(4)), un8(lane(5)), un8(0.25), un8(1.0)]);
                    }
                }
            }
        }
        img
    }

    #[test]
    fn mock3d_perspective_varying_matches_cpu_reference() {
        // A clip-space position and two lanes to interpolate, both from the vertex buffer.
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec4f, nil)
                st: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                uv: shader.varying(vec2f)
                vertex: fn() {
                    self.uv = self.st
                    self.vertex_pos = self.geom
                }
                fragment: fn() { self.pixel = vec4f(self.uv.x, self.uv.y, 0.25, 1.0) }
            }"#,
        )
        .unwrap();
        assert_eq!((bin.geometry_words, bin.instance_words), (6, 0));
        let (w, h) = (64u32, 48u32);
        // A corner at normalized (x, y), depth z, clip w, with its two lanes.
        let v = |x: f32, y: f32, z: f32, cw: f32, s: f32, t: f32| [x * cw, y * cw, z * cw, cw, s, t];
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        let mut draw = |verts: &[[f32; 6]], depth: Option<f32>| {
            let mut s = Scene::new(bin.clone(), w, h);
            verts.iter().for_each(|v| s.vertex(&[("geom", &v[..4]), ("st", &v[4..])]));
            s.depth = depth;
            render(&tx, &mut dev, &s).unwrap()
        };

        // (1) One triangle whose corners are at w = 1, 2 and 4.
        let persp = [v(-0.75, -0.75, 0.5, 1.0, 0.0, 0.0), v(0.75, -0.5, 0.5, 2.0, 1.0, 0.0), v(-0.25, 0.75, 0.5, 4.0, 0.0, 1.0)];
        let frame = draw(&persp, None);
        assert_same(&frame.rgba, &reference(&persp, w, h, None), w, "the perspective triangle, bit for bit");
        // And the reference is perspective-correct: against the exact rational interpolation
        // (in f64, from the snapped corners), no byte is more than one step away, and a lane
        // interpolated linearly in the window would be far off.
        let fixed = |k: usize| {
            let (x, y) = (persp[k][0] / persp[k][3] * 32.0 + 32.0, 24.0 - persp[k][1] / persp[k][3] * 24.0);
            ((x * 256.0).round_ties_even() as f64, (y * 256.0).round_ties_even() as f64)
        };
        let (p0, p1, p2) = (fixed(0), fixed(1), fixed(2));
        let edge = |a: (f64, f64), b: (f64, f64), c: (f64, f64)| (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
        let (mut covered, mut worst, mut off_linear) = (0, 0i32, 0i32);
        for py in 0..h {
            for px in 0..w {
                let t = texel(&frame.rgba, w, px, py);
                if t[3] == 0 {
                    continue;
                }
                covered += 1;
                let c = (f64::from(px) * 256.0 + 128.0, f64::from(py) * 256.0 + 128.0);
                let l = [edge(p1, p2, c), edge(p2, p0, c), edge(p0, p1, c)].map(|e| e / edge(p0, p1, p2));
                let over_w: f64 = (0..3).map(|k| l[k] / f64::from(persp[k][3])).sum();
                for (lane, n) in [(0usize, 4usize), (1, 5)] {
                    let exact: f64 = (0..3).map(|k| l[k] * f64::from(persp[k][n]) / f64::from(persp[k][3])).sum::<f64>() / over_w;
                    let linear: f64 = (0..3).map(|k| l[k] * f64::from(persp[k][n])).sum();
                    worst = worst.max((i32::from(t[lane]) - (exact * 255.0).round() as i32).abs());
                    off_linear = off_linear.max((i32::from(t[lane]) - (linear * 255.0).round() as i32).abs());
                }
                assert_eq!((t[2], t[3]), (64, 255), "the constant lanes at ({px}, {py})");
            }
        }
        assert!(covered > 400 && worst <= 1 && off_linear > 40, "{covered} pixels, {worst} steps from perspective-correct at worst, {off_linear} from window-linear");

        // (2) Clipping: a corner in front of the near plane, one beyond the far plane, and a
        // triangle wholly behind the eye, which draws nothing.
        let clipped = [
            v(-0.875, -0.5, 0.25, 1.0, 0.0, 0.0),
            v(0.0, -0.75, -0.5, 1.0, 1.0, 0.0),
            v(-0.5, 0.5, 0.5, 2.0, 0.0, 1.0),
            v(0.25, 0.0, 0.5, 1.0, 1.0, 1.0),
            v(0.875, 0.25, 1.5, 1.0, 0.0, 1.0),
            v(0.5, 0.875, 0.75, 3.0, 1.0, 0.0),
            v(-0.5, -0.5, -0.25, 1.0, 1.0, 1.0),
            v(0.5, -0.5, -0.5, 1.0, 1.0, 1.0),
            v(0.0, 0.5, -1.0, 2.0, 1.0, 1.0),
        ];
        let frame = draw(&clipped, None);
        assert_same(&frame.rgba, &reference(&clipped, w, h, None), w, "the clipped triangles, bit for bit");
        let whole: Vec<[f32; 6]> = clipped[..6].iter().map(|c| [c[0], c[1], 0.5 * c[3], c[3], c[4], c[5]]).collect();
        let count = |img: &[u8]| img.chunks(4).filter(|t| t[3] != 0).count();
        let (cut, uncut) = (count(&frame.rgba), count(&reference(&whole, w, h, None)));
        assert!(cut > 100 && cut < uncut, "the planes cut the two triangles: {cut} of their {uncut} pixels are drawn");

        // (3) Depth: a tilted triangle, then one at a constant depth that passes where it is
        // nearer. Colour and the depth target both match.
        let tilted = [
            v(-0.75, -0.75, 0.125, 1.0, 0.0, 0.0),
            v(0.75, -0.75, 0.875, 1.0, 1.0, 0.0),
            v(0.0, 0.75, 0.5, 2.0, 0.0, 1.0),
            v(-0.5, -0.875, 0.375, 1.0, 1.0, 1.0),
            v(0.875, 0.0, 0.375, 1.0, 1.0, 0.5),
            v(-0.5, 0.875, 0.375, 1.0, 0.5, 1.0),
        ];
        let frame = draw(&tilted, Some(0.5));
        let mut want_depth = vec![0.5f32; (w * h) as usize];
        let want = reference(&tilted, w, h, Some(&mut want_depth));
        assert_same(&frame.rgba, &want, w, "the depth-tested triangles, bit for bit");
        assert_eq!(frame.depth, want_depth, "and the depth they left");
        let (kept, nearer) = (want_depth.iter().filter(|&&z| z == 0.5).count(), want_depth.iter().filter(|&&z| z == 0.375).count());
        assert!(kept > 500 && nearer > 300 && want_depth.iter().any(|&z| z < 0.375), "{kept} texels kept the clear, {nearer} took the second triangle, some the first");
        // A fragment that fails writes neither target: the first triangle shows where it is
        // nearer than the second.
        let first_only = reference(&tilted[..3], w, h, None);
        assert!((0..(w * h) as usize).any(|at| want_depth[at] < 0.375 && want[4 * at..4 * at + 4] == first_only[4 * at..4 * at + 4]));
    }

    #[test]
    fn mock3d_instanced_quads_blend_over_exact() {
        let bin = splash_draw_binary(QUADS).unwrap();
        let (w, h) = (64u32, 64u32);
        let (gain, cut) = (8.0f32, 0.875f32);
        // Rectangles in pixels and their colours. Record 0 is never drawn: the draw starts at
        // instance 1.
        let quads: [([u32; 4], [f32; 4]); 6] = [
            ([0, 0, 64, 64], [1.0, 0.0, 1.0, 1.0]),
            ([4, 4, 32, 32], [1.0, 0.5, 0.25, 1.0]),
            ([20, 12, 32, 16], [0.25, 0.5, 0.5, 0.5]),
            ([8, 24, 16, 32], [0.5, 0.25, 0.75, 0.75]),
            ([40, 40, 16, 16], [1.0, 1.0, 1.0, 0.25]),
            ([16, 16, 32, 32], [0.75, 0.25, 0.5, 0.5]),
        ];
        let mut s = Scene::new(bin, w, h);
        UNIT_QUAD.iter().for_each(|v| s.vertex(&[("geom", v)]));
        for (rect, tint) in &quads {
            let unit: [f32; 4] = core::array::from_fn(|k| rect[k] as f32 / [w, h, w, h][k] as f32);
            s.instance(&[("rect", &unit), ("tint", tint)]);
        }
        (s.first_instance, s.instances) = (1, 5);
        s.uniforms = vec![(LiveId::from_str("gain"), vec![gain.to_bits()]), (LiveId::from_str("cut"), vec![cut.to_bits()])];
        s.blend = Some(Blend::PREMUL_OVER);
        s.clear = [0.125, 0.25, 0.5, 1.0];

        // What the shader says, pixel by pixel: every number here is exact in f32, so there is
        // one right answer. A fragment in the lowest eighth of its quad is discarded.
        let mut want: Vec<u8> = (0..w * h).flat_map(|_| [32, 64, 128, 255]).collect();
        let mut shaded = 0u64;
        for (rect, tint) in &quads[1..] {
            let [x0, y0, qw, qh] = *rect;
            for py in y0..y0 + qh {
                for px in x0..x0 + qw {
                    shaded += 1;
                    let uv = [(px as f32 + 0.5 - x0 as f32) / qw as f32, (py as f32 + 0.5 - y0 as f32) / qh as f32];
                    if uv[1] > cut {
                        continue;
                    }
                    let src = [tint[0] * uv[0], tint[1] * uv[1], tint[2] * (gain / qw as f32), tint[3]];
                    let at = 4 * (py * w + px) as usize;
                    let dst = over(want[at..at + 4].try_into().unwrap(), src);
                    want[at..at + 4].copy_from_slice(&dst);
                }
            }
        }
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        let frame = render(&tx, &mut dev, &s).unwrap();
        assert_same(&frame.rgba, &want, w, "the blended quads");
        assert_eq!((frame.stats.draws_3d, frame.stats.fragments_3d), (5, shaded), "five instances, one fragment a covered pixel: no pixel of a quad's diagonal twice");
        // The picture has what it is meant to show: untouched clear, an opaque quad, layers.
        assert_eq!(texel(&want, w, 60, 2), [32, 64, 128, 255]);
        assert_eq!(texel(&want, w, 4, 4), [un8(1.0 / 64.0), un8(0.5 / 64.0), un8(0.25 * 0.25), 255]);
        assert_eq!(texel(&want, w, 5, 33), [32, 64, 128, 255], "rows 32 to 35 of the first quad are discarded");
        assert!(want.chunks(4).collect::<std::collections::HashSet<_>>().len() > 1000, "a picture of many colours");
        s.emit("quad", &want);
    }

    #[test]
    fn mock3d_indexed_instanced_matches_array_draw() {
        // The blended quads of `mock3d_instanced_quads_blend_over_exact`, drawn from six
        // vertices, and from the quad's four corners through an index buffer.
        let (w, h) = (64u32, 64u32);
        let quads: [([u32; 4], [f32; 4]); 4] =
            [([4, 4, 32, 32], [1.0, 0.5, 0.25, 1.0]), ([20, 12, 32, 16], [0.25, 0.5, 0.5, 0.5]), ([8, 24, 16, 32], [0.5, 0.25, 0.75, 0.75]), ([16, 16, 33, 31], [0.75, 0.25, 0.5, 0.5])];
        let scene = |corners: &[[f32; 2]], indices: Option<(Vec<u32>, bool, u32)>| {
            let mut s = Scene::new(splash_draw_binary(QUADS).unwrap(), w, h);
            corners.iter().for_each(|v| s.vertex(&[("geom", v)]));
            // Record 0 is never drawn: the draw starts at instance 1.
            s.instance(&[("rect", &[0.0, 0.0, 1.0, 1.0]), ("tint", &[1.0, 0.0, 1.0, 1.0])]);
            for (rect, tint) in &quads {
                let unit: [f32; 4] = core::array::from_fn(|k| rect[k] as f32 / [w, h, w, h][k] as f32);
                s.instance(&[("rect", &unit), ("tint", tint)]);
            }
            (s.first_instance, s.instances) = (1, 4);
            s.uniforms = vec![(LiveId::from_str("gain"), vec![8f32.to_bits()]), (LiveId::from_str("cut"), vec![0.875f32.to_bits()])];
            s.blend = Some(Blend::PREMUL_OVER);
            s.clear = [0.125, 0.25, 0.5, 1.0];
            s.indices = indices;
            s
        };
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        let array = render(&tx, &mut dev, &scene(&UNIT_QUAD, None)).unwrap();
        assert_eq!(array.stats.draws_3d, 4);
        assert!(array.rgba.chunks(4).collect::<std::collections::HashSet<_>>().len() > 500, "a picture of many colours");
        // The same two triangles by index. Indices before the first one drawn name corner 3
        // three times: a draw that ignored its first index would show a degenerate triangle.
        let corners = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let order = [0u32, 1, 2, 0, 2, 3];
        // 16-bit and 32-bit indices; a first index; and a first index past 16 bits.
        for (wide, lead, what) in [(false, 0u32, "16-bit indices"), (true, 0, "32-bit indices"), (false, 3, "16-bit indices from index 3"), (true, 70_000, "32-bit indices from index 70000")] {
            let mut indices = vec![3u32; lead as usize];
            indices.extend(order);
            let got = render(&tx, &mut dev, &scene(&corners, Some((indices, wide, lead)))).unwrap();
            assert_same(&got.rgba, &array.rgba, w, what);
            assert_eq!((got.stats.draws_3d, got.stats.fragments_3d), (array.stats.draws_3d, array.stats.fragments_3d), "{what}: the same instances and fragments");
        }
        assert_eq!(dev.vram_live_allocs(), 0);
        // An index naming a vertex the stream does not hold stops the channel: nothing is
        // read past the vertex buffer.
        let past = render(&tx, &mut dev, &scene(&corners, Some((vec![0, 1, 9], false, 0))));
        assert!(matches!(past, Err(NvError::Mmu(_))), "an index past the vertex buffer: {:?}", past.err());
    }

    #[test]
    fn depth_comparison_filters_visibility_in_the_software_channel() {
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                shadow: shader.texture_depth(f32)
                dimensions: shader.texture_depth(f32)
                vertex: fn() {
                    self.vertex_pos = vec4f(self.geom.x * 2.0 - 1.0, 1.0 - self.geom.y * 2.0, 0.0, 1.0)
                }
                fragment: fn() {
                    let uv = vec2f(1.0, 1.0) / self.dimensions.size()
                    self.pixel = vec4f(self.shadow.sample_compare(uv, 0.125), self.shadow.sample_compare(uv, 0.5),
                                       self.shadow.sample_compare(uv, 0.875), self.shadow.sample_compare(uv, 1.0))
                }
            }"#,
        ).unwrap();
        let bytes = bin.encode().unwrap();
        assert!(NvDrawBinary::decode(&bytes).is_err(), "physical channels gate comparison sampling");
        let mut scene = Scene::new(NvDrawBinary::decode_software(&bytes).unwrap(), 2, 2);
        assert!(scene.bin.texture(LiveId::from_str("dimensions")).unwrap().compare, "a size-only binding keeps the depth view");
        UNIT_QUAD.iter().for_each(|v| scene.vertex(&[("geom", v)]));
        let depths = [0.125f32, 0.5, 0.75, 0.875].into_iter().flat_map(f32::to_le_bytes).collect();
        scene.textures.push((LiveId::from_str("shadow"), 2, 2, depths));
        scene.textures.push((LiveId::from_str("dimensions"), 2, 2, vec![0; 16]));
        let tx = SimNvTransport::default();
        let frame = render(&tx, &mut boot(&tx), &scene).unwrap();
        assert_eq!(frame.rgba, [255, 191, 64, 0].repeat(4));
    }

    #[test]
    fn one_texture_can_use_two_samplers_before_another_texture() {
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                tex: shader.texture_2d(f32)
                other: shader.texture_2d(f32)
                vertex: fn() {
                    self.vertex_pos = vec4f(self.geom.x * 2.0 - 1.0, 1.0 - self.geom.y * 2.0, 0.0, 1.0)
                }
                fragment: fn() {
                    let uv = vec2f(0.375, 0.5)
                    let a = self.tex.sample_nearest(uv)
                    let b = self.tex.sample(uv)
                    let c = self.other.sample_nearest(uv)
                    self.pixel = vec4f(a.x, b.x, c.y, self.tex.size().x * 0.5)
                }
            }"#,
        ).unwrap();
        let bin = NvDrawBinary::decode(&bin.encode().unwrap()).unwrap();
        assert_eq!(bin.texture_groups().map(|g| g.len()).collect::<Vec<_>>(), [2, 1]);
        assert_eq!(bin.cbuf0_bytes, 20, "three handles and one size");
        let (tex, other) = (LiveId::from_str("tex"), LiveId::from_str("other"));
        assert!(bin.pack_cbuf0(&[], &[(tex, 0)]).is_err(), "missing the second sampler");
        let mut bad = bin.clone();
        bad.textures[1].filter = bad.textures[0].filter;
        bad.textures[1].address = bad.textures[0].address;
        assert!(bad.validate().is_err(), "duplicate sampler");
        bad = bin.clone();
        bad.textures.swap(1, 2);
        assert!(bad.validate().is_err(), "split texture group");
        let mut scene = Scene::new(bin, 2, 2);
        UNIT_QUAD.iter().for_each(|v| scene.vertex(&[("geom", v)]));
        scene.textures = vec![(tex, 2, 1, vec![0, 0, 0, 255, 255, 0, 0, 255]), (other, 1, 1, vec![0, 177, 0, 255])];
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        let frame = render(&tx, &mut dev, &scene).unwrap();
        // u=3/8 is in texel 0, a quarter of the distance from its centre to texel 1.
        assert_eq!(frame.rgba, [0, 64, 177, 255].repeat(4));
    }

    #[test]
    fn mock3d_textured_quad_nearest_and_linear() {
        // Two textures, one read nearest and one linear (clamped), both with the level the
        // quad's own derivatives give; an instance lane picks which one a quad shows.
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                rect: shader.instance(vec4f)
                pick: shader.instance(f32)
                near: shader.texture_2d(f32)
                lin: shader.texture_2d(f32)
                uv: shader.varying(vec2f)
                vertex: fn() {
                    self.uv = self.geom
                    let p = self.rect.xy + self.geom * self.rect.zw
                    self.vertex_pos = vec4f(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0)
                }
                fragment: fn() {
                    let a = self.near.sample_nearest(self.uv)
                    let b = self.lin.sample(self.uv)
                    self.pixel = a * (1.0 - self.pick) + b * self.pick
                }
            }"#,
        )
        .unwrap();
        let (near, lin) = (LiveId::from_str("near"), LiveId::from_str("lin"));
        let sampler = |name| bin.texture(name).map(|t| (t.filter, t.address));
        assert_eq!(sampler(near).map(|s| s.0), Some(TscFilter::Point));
        assert_eq!(sampler(lin), Some((TscFilter::Linear, TscAddress::ClampToEdge)));
        assert_eq!((bin.geometry_words, bin.instance_words, bin.cbuf0_bytes), (2, 5, 8), "two handle words and nothing else in bank 0");

        let (w, h) = (64u32, 32u32);
        // An 8x8 and a 16x16 texture, every texel its own colour.
        let near_px: Vec<u8> = (0..8u32).flat_map(|j| (0..8u32).flat_map(move |i| [(i * 32 + j) as u8, (255 - i * 16) as u8, (j * 29 + 7) as u8, 255])).collect();
        let lin_px: Vec<u8> = (0..16u32).flat_map(|j| (0..16u32).flat_map(move |i| [(i * 17) as u8, (j * 17) as u8, ((i * 5 + j * 11) * 3 % 256) as u8, (128 + i * 4 + j * 4) as u8])).collect();
        let mut s = Scene::new(bin, w, h);
        UNIT_QUAD.iter().for_each(|v| s.vertex(&[("geom", v)]));
        // The left half shows the first texture four pixels a texel, the right half the
        // second two pixels a texel.
        s.instance(&[("rect", &[0.0, 0.0, 0.5, 1.0]), ("pick", &[0.0])]);
        s.instance(&[("rect", &[0.5, 0.0, 0.5, 1.0]), ("pick", &[1.0])]);
        s.instances = 2;
        s.textures = vec![(near, 8, 8, near_px.clone()), (lin, 16, 16, lin_px.clone())];

        let mut want = vec![0u8; (4 * w * h) as usize];
        let mut worst = 0f64;
        for py in 0..h {
            for px in 0..w {
                let at = 4 * (py * w + px) as usize;
                if px < 32 {
                    // Nearest: the texel the pixel centre falls in, exactly its bytes.
                    want[at..at + 4].copy_from_slice(&texel(&near_px, 8, px / 4, py / 4));
                    continue;
                }
                // Linear: the centre is a quarter or three quarters of the way between two
                // texel centres on each axis, and the edge texel repeats past the border.
                let axis = |p: u32| {
                    let x = (p as f32 + 0.5) / 2.0 - 0.5;
                    let (i, f) = (x.floor(), x - x.floor());
                    ((i as i32).clamp(0, 15) as u32, (i as i32 + 1).clamp(0, 15) as u32, f)
                };
                let ((x0, x1, fx), (y0, y1, fy)) = (axis(px - 32), axis(py));
                assert!([0.25, 0.75].contains(&fx) && [0.25, 0.75].contains(&fy));
                let t = |x, y| texel(&lin_px, 16, x, y).map(|b| f32::from(b) / 255.0);
                let (t00, t10, t01, t11) = (t(x0, y0), t(x1, y0), t(x0, y1), t(x1, y1));
                for c in 0..4 {
                    let v = (t00[c] * (1.0 - fx) + t10[c] * fx) * (1.0 - fy) + (t01[c] * (1.0 - fx) + t11[c] * fx) * fy;
                    want[at + c] = un8(v);
                    // The same weights on the bytes, in f64: the filtered byte is that value.
                    let b = |x, y| f64::from(texel(&lin_px, 16, x, y)[c]);
                    let (fx, fy) = (f64::from(fx), f64::from(fy));
                    let exact = (b(x0, y0) * (1.0 - fx) + b(x1, y0) * fx) * (1.0 - fy) + (b(x0, y1) * (1.0 - fx) + b(x1, y1) * fx) * fy;
                    worst = worst.max((f64::from(want[at + c]) - exact).abs());
                }
            }
        }
        assert!(worst <= 0.5 + 1e-3, "the filtered bytes are the weighted bytes rounded ({worst} off at worst)");
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        let frame = render(&tx, &mut dev, &s).unwrap();
        assert_same(&frame.rgba, &want, w, "the textured quads");
        assert_eq!((frame.stats.draws_3d, frame.stats.fragments_3d), (2, u64::from(w * h)));
        s.emit("tex", &want);
    }

    // --- Slice 6C: scenes of several draws, as a frame of the HAL gives them ---

    /// The HAL's `Draw` flag bits a scene's draws carry.
    const DRAW_DEPTH_WRITE: u32 = 1;
    const DRAW_BLEND: u32 = 4;
    const DRAW_INDEX_U32: u32 = 8;
    /// The HAL's buffer kinds.
    const BUFFER_INSTANCE: u32 = 0;
    const BUFFER_VERTEX: u32 = 1;
    const BUFFER_INDEX: u32 = 2;
    const NO_BUFFER: u32 = u32::MAX;

    /// One draw of a scene: resources by their index in the scene, and what a HAL `Draw` says.
    #[derive(Clone)]
    struct S6cDraw {
        pipeline: u32,
        vb: u32,
        ib: u32,
        /// First index and index count.
        index: [u32; 2],
        /// The instance buffer (`NO_BUFFER`: none), its first row and its rows.
        inst: [u32; 3],
        /// Runs of those rows drawn (first, count); none: all of them.
        ranges: Vec<[u32; 2]>,
        flags: u32,
        scissor: Option<[u32; 4]>,
        textures: Vec<u32>,
        /// The draw call's, the list's, the shader's own and the scope uniforms.
        blocks: [Vec<u8>; 4],
    }

    struct S6cFrame {
        pass_block: Vec<u8>,
        draws: Vec<S6cDraw>,
        /// What the frame must be: tight RGBA rows.
        want: Vec<u8>,
    }

    /// A scene the KVM gate's sessions draw through the HAL (`MAKEPAD_S6C_EMIT_DIR`), with
    /// the frames it must give:
    ///
    /// ```text
    /// 0   "S6CSCENE"   8  u32 width, height, frames, pipelines, textures, buffers
    /// 32  u32 depth target (0 none, 1 DEPTH32F), f32 clear depth, 4 f32 clear colour
    /// 56  pipelines (u32 bytes, the MKPGFX1 container), textures (u32 width, height, RGBA
    ///     bytes), buffers (u32 kind, u32 bytes, the bytes), then each frame:
    ///     u32 pass uniform bytes, the bytes, u32 draws, each draw
    ///       u32 pipeline, vertex buffer, index buffer, first index, indices, instance
    ///           buffer, first row, rows, flags, ranges, textures, scissored (0, 1)
    ///       4 u32 scissor (x, y, w, h), the ranges (u32 first, count), the textures (u32),
    ///       4 uniform blocks (u32 bytes, the bytes)
    ///     and the frame, width x height RGBA bytes
    /// ```
    struct S6cScene {
        w: u32,
        h: u32,
        depth: Option<f32>,
        clear: [f32; 4],
        pipelines: Vec<NvDrawBinary>,
        /// Width, height and tight RGBA bytes.
        textures: Vec<(u32, u32, Vec<u8>)>,
        /// Kind and bytes.
        buffers: Vec<(u32, Vec<u8>)>,
        frames: Vec<S6cFrame>,
    }

    impl S6cScene {
        fn file(&self) -> Vec<u8> {
            fn put(b: &mut Vec<u8>, v: &[u32]) {
                v.iter().for_each(|v| b.extend_from_slice(&v.to_le_bytes()));
            }
            fn blob(b: &mut Vec<u8>, bytes: &[u8]) {
                put(b, &[bytes.len() as u32]);
                b.extend_from_slice(bytes);
            }
            let mut b = b"S6CSCENE".to_vec();
            put(&mut b, &[self.w, self.h, self.frames.len() as u32, self.pipelines.len() as u32, self.textures.len() as u32, self.buffers.len() as u32]);
            put(&mut b, &[u32::from(self.depth.is_some()), self.depth.unwrap_or(0.0).to_bits()]);
            put(&mut b, &self.clear.map(f32::to_bits));
            self.pipelines.iter().for_each(|p| blob(&mut b, &p.encode().unwrap()));
            for (w, h, rgba) in &self.textures {
                put(&mut b, &[*w, *h]);
                b.extend_from_slice(rgba);
            }
            for (kind, bytes) in &self.buffers {
                put(&mut b, &[*kind]);
                blob(&mut b, bytes);
            }
            for f in &self.frames {
                blob(&mut b, &f.pass_block);
                put(&mut b, &[f.draws.len() as u32]);
                for d in &f.draws {
                    put(&mut b, &[d.pipeline, d.vb, d.ib, d.index[0], d.index[1], d.inst[0], d.inst[1], d.inst[2], d.flags, d.ranges.len() as u32, d.textures.len() as u32, u32::from(d.scissor.is_some())]);
                    put(&mut b, &d.scissor.unwrap_or([0; 4]));
                    d.ranges.iter().for_each(|r| put(&mut b, r));
                    put(&mut b, &d.textures);
                    d.blocks.iter().for_each(|u| blob(&mut b, u));
                }
                b.extend_from_slice(&f.want);
            }
            b
        }
    }

    /// Where the gate asked for the scenes and blobs, if it did.
    fn s6c_emit(name: &str, bytes: &[u8]) {
        if let Some(dir) = std::env::var_os("MAKEPAD_S6C_EMIT_DIR") {
            std::fs::write(std::path::PathBuf::from(dir).join(name), bytes).unwrap();
        }
    }

    /// The sampler pool every scene binds: each filter with each address mode, so a texture
    /// read with any sampler a container can ask for has its entry.
    fn sampler_index(filter: TscFilter, address: TscAddress) -> u32 {
        4 * (filter as u32 - 1) + address as u32
    }

    /// Draws every frame of the scene with `Push3d`, the way a HAL frame says to: each draw's
    /// bank from the frame's uniform blocks by its pipeline's copy list, its state from its
    /// flags, one indexed draw a run of instance rows. Returns each frame's colour target as
    /// tight RGBA rows; everything allocated is freed again.
    fn render_s6c(dev: &mut NvDevice<SimNvTransport>, s: &S6cScene) -> Result<Vec<Vec<u8>>, NvError> {
        dev.ensure_3d()?;
        let mut vram = SceneVram(Vec::new());
        let mut code = Vec::new();
        for bin in &s.pipelines {
            code.push((vram.put(dev, &bin.vertex.image())?, vram.put(dev, &bin.fragment.image())?, bin.bank_copies()));
        }
        let mut buffers = Vec::new();
        for (_, bytes) in &s.buffers {
            buffers.push(vram.put(dev, bytes)?);
        }
        let mut tic = Vec::new();
        for (tw, th, rgba) in &s.textures {
            let view = vram.texture(dev, *tw, *th, SurfaceFormat::Rgba8, rgba)?;
            tic.extend_from_slice(&entry_bytes(&view.encode()?));
        }
        let mut tsc = Vec::new();
        for filter in [TscFilter::Point, TscFilter::Linear] {
            for address in [TscAddress::Wrap, TscAddress::Mirror, TscAddress::ClampToEdge, TscAddress::Border] {
                assert_eq!(tsc.len() as u32, 32 * sampler_index(filter, address));
                tsc.extend_from_slice(&entry_bytes(&Tsc::new(filter, address).encode()));
            }
        }
        let pools = if tic.is_empty() { None } else { Some((vram.put(dev, &tic)?, vram.put(dev, &tsc)?)) };
        let color = vram.image(dev, s.w, s.h, SurfaceFormat::Rgba8)?;
        let depth = match s.depth {
            Some(_) => Some(vram.image(dev, s.w, s.h, SurfaceFormat::Depth32F)?),
            None => None,
        };
        let mut frames = Vec::new();
        for f in &s.frames {
            let mut pb = PushBuf::new();
            let mut p = Push3d::new(&mut pb);
            p.set_targets(&[&color], depth.as_ref());
            p.set_raster(&raster(s.w, s.h, None));
            p.clear(Some((0, s.clear)), s.depth);
            if let Some((tic_at, tsc_at)) = pools {
                p.set_pools(tic_at, s.textures.len() as u32, tsc_at, 8);
            }
            for d in &f.draws {
                let (bin, (vs, fs, copies)) = (&s.pipelines[d.pipeline as usize], &code[d.pipeline as usize]);
                let mut blocks: [&[u8]; block::COUNT] = [&[]; block::COUNT];
                blocks[usize::from(block::PASS)] = &f.pass_block;
                for (k, bytes) in d.blocks.iter().enumerate() {
                    blocks[usize::from(block::DRAW_CALL) + k] = bytes;
                }
                let mut handles = Vec::new();
                let mut sizes = Vec::new();
                for (group, &k) in bin.texture_groups().zip(&d.textures) {
                    let size = s.textures.get(k as usize).map_or([0.0; 2], |t| [t.0 as f32, t.1 as f32]);
                    for t in group {
                        handles.push(handle(k, sampler_index(t.filter, t.address)));
                        sizes.push(size);
                    }
                }
                let bank = bin.pack_bank(copies, &blocks, &handles, &sizes)?;
                let wide = d.flags & DRAW_INDEX_U32 != 0;
                p.set_raster(&RasterState {
                    scissor: d.scissor,
                    depth_test: depth.is_some(),
                    depth_write: d.flags & DRAW_DEPTH_WRITE != 0,
                    depth_func: Compare::LessEqual,
                    blend: (d.flags & DRAW_BLEND != 0).then_some(Blend::PREMUL_OVER),
                    ..raster(s.w, s.h, None)
                });
                let mut streams = vec![VertexStream { ptr: buffers[d.vb as usize], len: s.buffers[d.vb as usize].1.len() as u64, stride: bin.geometry_stride(), per_instance: false }];
                if bin.instance_words != 0 {
                    streams.push(VertexStream { ptr: buffers[d.inst[0] as usize], len: s.buffers[d.inst[0] as usize].1.len() as u64, stride: bin.instance_stride(), per_instance: true });
                }
                p.set_streams(&streams, &bin.vertex_attrs());
                if !bank.is_empty() {
                    let at = vram.put(dev, &bank)?;
                    p.set_cbuf0(Stage::Vertex, at, bank.len() as u32);
                    p.set_cbuf0(Stage::Fragment, at, bank.len() as u32);
                } else {
                    p.unbind_cbuf0(Stage::Vertex);
                    p.unbind_cbuf0(Stage::Fragment);
                }
                p.set_programs(&StageCode { addr: *vs, reg_count: u32::from(bin.vertex.reg_count) }, &StageCode { addr: *fs, reg_count: u32::from(bin.fragment.reg_count) });
                p.set_index_buffer(buffers[d.ib as usize], s.buffers[d.ib as usize].1.len() as u64, wide);
                let whole = [[0, d.inst[2]]];
                for [first, rows] in if d.ranges.is_empty() { &whole[..] } else { &d.ranges[..] } {
                    p.draw_indexed(d.index[0], d.index[1], wide, d.inst[1] + first, *rows);
                }
            }
            let fence = dev.submit_3d(&pb)?;
            dev.wait_fence(fence, 5000)?;
            frames.push(read_color(dev, &color));
        }
        vram.free(dev)?;
        Ok(frames)
    }

    fn f32s(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|f| f.to_le_bytes()).collect()
    }

    /// The interface scene: one shader, thirteen draws of instanced quads from a four-corner
    /// vertex buffer and a 16-bit index buffer. Two textures read nearest, a tint an instance,
    /// a fade a draw (the shader's own uniform) and a tone a pass (the pass's block); all but
    /// the first draw blend, every other one is scissored, one draws two runs of its rows.
    fn ui_scene() -> S6cScene {
        let bin = splash_draw_binary(
            r#"
            let DrawPassUniforms = struct{tone: vec4f}
            {
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                rect: shader.instance(vec4f)
                tint: shader.instance(vec4f)
                pick: shader.instance(f32)
                DrawPassUniforms: shader.uniform_buffer(DrawPassUniforms)
                fade: shader.uniform(vec4f)
                icons: shader.texture_2d(f32)
                glyphs: shader.texture_2d(f32)
                uv: shader.varying(vec2f)
                vertex: fn() {
                    self.uv = self.geom
                    let p = self.rect.xy + self.geom * self.rect.zw
                    self.vertex_pos = vec4f(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0)
                }
                fragment: fn() {
                    let a = self.icons.sample_nearest(self.uv)
                    let b = self.glyphs.sample_nearest(self.uv)
                    let t = a * (1.0 - self.pick) + b * self.pick
                    self.pixel = t * self.tint * self.fade * self.DrawPassUniforms.tone
                }
            }"#,
        )
        .unwrap();
        assert_eq!((bin.geometry_words, bin.instance_words, bin.textures.len()), (2, 9, 2));
        let from = |name: &str| bin.uniform(LiveId::from_str(name)).map(|u| (u.block, u.src_offset, u.words));
        assert_eq!((from("DrawPassUniforms"), from("fade")), (Some((block::PASS, 0, 4)), Some((block::DYN, 0, 4))));
        let (w, h) = (128u32, 64u32);
        // Two 8x8 textures, every texel its own colour; the second with its own alpha.
        let icons: Vec<u8> = (0..8u32).flat_map(|j| (0..8u32).flat_map(move |i| [(i * 32 + j) as u8, (255 - i * 16) as u8, (j * 29 + 7) as u8, 255])).collect();
        let glyphs: Vec<u8> = (0..8u32).flat_map(|j| (0..8u32).flat_map(move |i| [(i * 9 + j * 3) as u8, (j * 17) as u8, (i * 13) as u8, (96 + i * 8 + j * 12) as u8])).collect();
        // The instance rows: a rectangle in pixels (whole texels of 2, 4 or 8 pixels), a tint
        // of halves and quarters and the texture it shows. Row 0 is the backdrop.
        let dyadic = [1.0f32, 0.5, 0.25, 0.75];
        let mut rows: Vec<([u32; 4], [f32; 4], u32)> = vec![([0, 0, w, h], [1.0; 4], 0)];
        for i in 1..21u32 {
            let rect = [(i * 40) % 64, (i * 24) % 32, [16, 32, 64][(i % 3) as usize], [16, 32][(i % 2) as usize]];
            let tint = core::array::from_fn(|c| dyadic[((i as usize) + c) % 4]);
            rows.push((rect, tint, i % 2));
        }
        let inst: Vec<u8> = rows.iter().flat_map(|(r, tint, pick)| bin.pack_instance(&[(LiveId::from_str("rect"), &core::array::from_fn::<f32, 4, _>(|k| r[k] as f32 / [w, h, w, h][k] as f32)[..]), (LiveId::from_str("tint"), &tint[..]), (LiveId::from_str("pick"), &[*pick as f32][..])]).unwrap()).collect();
        let corners: Vec<u8> = [[0.0f32, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]].iter().flat_map(|c| bin.pack_vertex(&[(LiveId::from_str("geom"), &c[..])]).unwrap()).collect();
        let indices: Vec<u8> = [0u16, 1, 2, 0, 2, 3].iter().flat_map(|i| i.to_le_bytes()).collect();

        let tone = [1.0f32, 0.5, 1.0, 1.0];
        let draw = |first: u32, n: u32, flags: u32, scissor: Option<[u32; 4]>, fade: f32, ranges: Vec<[u32; 2]>| S6cDraw { pipeline: 0, vb: 0, ib: 1, index: [0, 6], inst: [2, first, n], ranges, flags, scissor, textures: vec![0, 1], blocks: [Vec::new(), Vec::new(), f32s(&[fade; 4]), Vec::new()] };
        let mut draws = vec![draw(0, 1, 0, None, 1.0, Vec::new())];
        for k in 0..10u32 {
            let scissor = (k % 2 == 1).then_some([8 * k, 4 * k, 48, 32]);
            draws.push(draw(1 + 2 * k, 2, DRAW_BLEND, scissor, if k % 3 == 0 { 0.5 } else { 1.0 }, Vec::new()));
        }
        draws.push(draw(1, 3, DRAW_BLEND, None, 0.5, vec![[0, 1], [2, 1]]));
        draws.push(draw(5, 1, DRAW_BLEND, Some([120, 60, 8, 4]), 1.0, Vec::new()));

        // What the shader says, pixel by pixel. A texel's channel is its byte over 255; every
        // factor after it is a power of two or the one tint, so each product has one rounding
        // whatever the order.
        let clear = [0.125f32, 0.25, 0.5, 1.0];
        let mut want: Vec<u8> = (0..w * h).flat_map(|_| clear.map(un8)).collect();
        for d in &draws {
            let fade = f32::from_le_bytes(d.blocks[2][..4].try_into().unwrap());
            let whole = [[0, d.inst[2]]];
            for [first, n] in if d.ranges.is_empty() { &whole[..] } else { &d.ranges[..] } {
                for (rect, tint, pick) in &rows[(d.inst[1] + first) as usize..][..*n as usize] {
                    let [x0, y0, qw, qh] = *rect;
                    let source = if *pick == 0 { &icons } else { &glyphs };
                    for py in y0..y0 + qh {
                        for px in x0..x0 + qw {
                            if d.scissor.is_some_and(|[sx, sy, sw, sh]| !(sx..sx + sw).contains(&px) || !(sy..sy + sh).contains(&py)) {
                                continue;
                            }
                            let t = texel(source, 8, (px - x0) * 8 / qw, (py - y0) * 8 / qh);
                            let src: [f32; 4] = core::array::from_fn(|c| f32::from(t[c]) / 255.0 * tint[c] * fade * tone[c]);
                            let at = 4 * (py * w + px) as usize;
                            let dst = if d.flags & DRAW_BLEND != 0 { over(want[at..at + 4].try_into().unwrap(), src) } else { src.map(un8) };
                            want[at..at + 4].copy_from_slice(&dst);
                        }
                    }
                }
            }
        }
        S6cScene {
            w,
            h,
            depth: None,
            clear,
            pipelines: vec![bin],
            textures: vec![(8, 8, icons), (8, 8, glyphs)],
            buffers: vec![(BUFFER_VERTEX, corners), (BUFFER_INDEX, indices), (BUFFER_INSTANCE, inst)],
            frames: vec![S6cFrame { pass_block: f32s(&tone), draws, want }],
        }
    }

    /// The mesh scene: a cube of eight corners and twelve triangles through a 32-bit index
    /// buffer, depth-tested (`LessEqual`) and written, seen from three angles: a frame an
    /// angle, each from its own eight vertices and its own run of the indices.
    fn mesh_scene() -> S6cScene {
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec4f, nil)
                st: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                uv: shader.varying(vec2f)
                vertex: fn() {
                    self.uv = self.st
                    self.vertex_pos = self.geom
                }
                fragment: fn() { self.pixel = vec4f(self.uv.x, self.uv.y, 0.25, 1.0) }
            }"#,
        )
        .unwrap();
        let (w, h) = (64u32, 48u32);
        // The faces as corner numbers (bit 0 x, bit 1 y, bit 2 z), two triangles each.
        const FACES: [[u32; 4]; 6] = [[0, 1, 3, 2], [4, 6, 7, 5], [0, 4, 5, 1], [2, 3, 7, 6], [0, 2, 6, 4], [1, 5, 7, 3]];
        let (mut verts, mut indices, mut frames) = (Vec::new(), Vec::new(), Vec::new());
        for (k, turn) in [0.4f32, 1.1, 2.3].into_iter().enumerate() {
            let (sy, cy, sx, cx) = (turn.sin(), turn.cos(), (turn * 0.5).sin(), (turn * 0.5).cos());
            let corners: Vec<[f32; 6]> = (0..8u32)
                .map(|c| {
                    let p = [0, 1, 2].map(|b| if c >> b & 1 == 1 { 0.75f32 } else { -0.75 });
                    // About y, then about x, then three units away; depth from 1 to 5.
                    let (x, z) = (p[0] * cy + p[2] * sy, p[2] * cy - p[0] * sy);
                    let (y, z) = (p[1] * cx - z * sx, z * cx + p[1] * sx + 3.0);
                    [x * 1.5, y * 2.0, (z - 1.0) * 1.25, z, (c & 1) as f32, (c >> 1 & 1) as f32 * 0.5 + (c >> 2) as f32 * 0.5]
                })
                .collect();
            assert!(corners.iter().all(|c| c[3] > 1.5 && c[0].abs() < c[3] && c[1].abs() < c[3] && c[2] > 0.0 && c[2] < c[3]), "the whole cube is inside the view");
            let tris: Vec<u32> = FACES.iter().flat_map(|f| [f[0], f[1], f[2], f[0], f[2], f[3]]).collect();
            let mut depth = vec![1.0f32; (w * h) as usize];
            let expanded: Vec<[f32; 6]> = tris.iter().map(|&i| corners[i as usize]).collect();
            let want = reference_cmp(&expanded, w, h, Some(&mut depth), true);
            let covered = depth.iter().filter(|&&z| z < 1.0).count();
            assert!(covered > 300 && covered < (w * h) as usize, "angle {k}: the cube covers {covered} pixels");
            // The depth test decides: drawn without it, the last faces drawn win elsewhere.
            assert_ne!(want, reference(&expanded, w, h, None), "angle {k}: hidden faces are hidden");
            frames.push(S6cFrame {
                pass_block: Vec::new(),
                draws: vec![S6cDraw { pipeline: 0, vb: 0, ib: 1, index: [indices.len() as u32, tris.len() as u32], inst: [NO_BUFFER, 0, 1], ranges: Vec::new(), flags: DRAW_DEPTH_WRITE | DRAW_INDEX_U32, scissor: None, textures: Vec::new(), blocks: Default::default() }],
                want,
            });
            indices.extend(tris.iter().map(|i| i + 8 * k as u32));
            verts.extend(corners);
        }
        assert!(frames[0].want != frames[1].want && frames[1].want != frames[2].want && frames[0].want != frames[2].want, "three angles, three pictures");
        let geom: Vec<u8> = verts.iter().flat_map(|v| bin.pack_vertex(&[(LiveId::from_str("geom"), &v[..4]), (LiveId::from_str("st"), &v[4..])]).unwrap()).collect();
        S6cScene { w, h, depth: Some(1.0), clear: [0.0; 4], pipelines: vec![bin], textures: Vec::new(), buffers: vec![(BUFFER_VERTEX, geom), (BUFFER_INDEX, indices.iter().flat_map(|i| i.to_le_bytes()).collect())], frames }
    }

    #[test]
    fn scene_ui_and_mesh_emit_with_reference() {
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        for (name, scene) in [("ui", ui_scene()), ("mesh", mesh_scene())] {
            let before = tx.with_hw(|hw, _| hw.stats);
            let got = render_s6c(&mut dev, &scene).unwrap();
            let after = tx.with_hw(|hw, _| hw.stats);
            assert_eq!(got.len(), scene.frames.len());
            for (k, (frame, f)) in got.iter().zip(&scene.frames).enumerate() {
                assert_same(frame, &f.want, scene.w, &format!("{name}, frame {k}: the driver's frame and the CPU's"));
            }
            let draws: u32 = scene.frames.iter().flat_map(|f| &f.draws).map(|d| if d.ranges.is_empty() { d.inst[2] } else { d.ranges.iter().map(|r| r[1]).sum() }).sum();
            assert_eq!(after.draws_3d - before.draws_3d, u64::from(draws), "{name}: one draw an instance");
            assert_eq!(dev.vram_live_allocs(), 0);
            s6c_emit(&format!("{name}.scene"), &scene.file());
        }
        let ui = ui_scene();
        assert!(ui.frames[0].draws.len() >= 12 && ui.frames[0].want.chunks(4).collect::<std::collections::HashSet<_>>().len() > 300, "an interface of many draws and colours");
        assert!(ui.w.max(ui.h) < 1 << 20, "inside the rasterizer's guard band");

        // The blobs a session of the gate offers as pipelines. Each of the first kind is the
        // interface shader with one thing wrong under a CRC that matches: the loader refuses
        // every one. The last passes the loader and never ends: its vertex program's first
        // instruction branches to itself.
        let good = &ui.pipelines[0];
        let bytes = good.encode().unwrap();
        let mut flipped = bytes.clone();
        flipped[crate::gfx_bin::MKPGFX_HEADER_LEN + 2 * makepad_os_nv_sass::sph::SPH_BYTES + 16 * (good.geometry.len() + good.instance.len()) + 16] ^= 0x10;
        let mut version = bytes.clone();
        version[crate::gfx_bin::MKPGFX_HEADER_LEN] ^= 0xE0;
        let stg = inst(Opc::Stg { width: MemWidth::B32, offset: 0 }, None, Some(0), Src::Reg(2));
        let past = inst(Opc::Mov, Some(good.fragment.reg_count), None, Src::Reg(0));
        let mut open = good.clone();
        let exit = open.vertex.code_bytes.chunks_exact(16).rposition(|w| disasm::decode(SassWord::from_bytes(w), 0).is_ok_and(|d| d.inst.opc == Opc::Exit)).unwrap();
        open.vertex.code_bytes[16 * exit..][..16].copy_from_slice(&isa_for(SassArch::Sm120).unwrap().encode_inst(&Inst::new(Opc::Nop), 16 * exit as u32, &[]).unwrap().to_bytes());
        let mut bad_branch = good.clone();
        let end = bad_branch.vertex.code_bytes.len() as u32;
        let word = isa_for(SassArch::Sm120).unwrap().encode_inst(&Inst::new(Opc::Bra { target: 0 }), 0, &[end]).unwrap();
        bad_branch.vertex.code_bytes[..16].copy_from_slice(&word.to_bytes());
        let refused = [
            ("bad_block", refix(flipped)),
            ("bad_header", refix(version)),
            ("bad_stg", file_of(good, &patched(good, makepad_os_nv_sass::Stage::Fragment, 0, &stg))),
            ("bad_register", file_of(good, &patched(good, makepad_os_nv_sass::Stage::Fragment, 0, &past))),
            ("bad_exit", file_of(good, &open)),
            ("bad_branch", file_of(good, &bad_branch)),
        ];
        for (name, file) in &refused {
            assert!(NvDrawBinary::decode(file).is_err(), "{name} was taken");
            assert_eq!((file.len(), crate::gsp_boot::crc32(&file[16..]).to_le_bytes()), (bytes.len(), file[12..16].try_into().unwrap()), "{name}: the file's length and checksum are right");
            s6c_emit(&format!("{name}.gfx"), file);
        }
        let mut looping = good.clone();
        looping.vertex.code_bytes[..16].copy_from_slice(&isa_for(SassArch::Sm120).unwrap().encode_inst(&Inst::new(Opc::Bra { target: 0 }), 0, &[0]).unwrap().to_bytes());
        looping.validate().unwrap();
        let file = looping.encode().unwrap();
        assert_eq!(NvDrawBinary::decode(&file).unwrap(), looping, "the endless program passes the loader");
        s6c_emit("loop.gfx", &file);
        // On a device it stops its channel at the step budget (a small one here).
        let tx = SimNvTransport::new(crate::mock_hw::MockConfig { step_budget: 1 << 16, ..Default::default() });
        let mut dev = boot(&tx);
        let mut scene = ui_scene();
        scene.pipelines[0] = looping;
        assert!(matches!(render_s6c(&mut dev, &scene), Err(NvError::Mmu(_))), "a program that never ends stops the channel that ran it");
    }

    struct NoMemory;

    impl Mock3dMem for NoMemory {
        fn read(&mut self, va: u64, _: &mut [u8]) -> Result<(), u64> { Err(va) }
        fn write(&mut self, va: u64, _: &[u8]) -> Result<(), u64> { Err(va) }
    }

    #[test]
    fn rejects_noncanonical_state_before_drawing() {
        let mut engine = Mock3d::new();
        for (reg, value) in [
            (0x133C, 1), (0x1340, 0x8006), (0x0260, 0x204), (0x1160, 0x40), (0x11DC, 0x40),
            (0x1C0C, 0), (0x0E04, 0xFFFF_0000), (0x1534, 0), (0x1538, 2), (0x15D0, 1),
            (0x10F8, 0x100), (0x2380, 0x80),
        ] {
            let err = engine.method(reg, value, &mut NoMemory).unwrap_err();
            assert!(matches!(err, Fault3d::Bad(ref reason) if reason.contains("CLASS_ERROR")), "{reg:#x} = {value:#x}: {err:?}");
            assert_eq!(engine.reg(reg), None);
        }
    }

    #[test]
    fn bankless_program_does_not_inherit_the_previous_selector() {
        let mut engine = Mock3d::new();
        let mut submit = |pb: &PushBuf| {
            for (_, method, value) in crate::pushbuf::decode_methods(&pb.words).unwrap() {
                engine.method(method, value, &mut NoMemory).unwrap();
            }
            engine.cbuf
        };
        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.init_state();
        p.set_cbuf0(Stage::Vertex, GpuPtr(0x1000), 16);
        p.set_cbuf0(Stage::Fragment, GpuPtr(0x2000), 320);
        assert_eq!(submit(&pb), [Some((0x1000, 256)), None, None, None, Some((0x2000, 512))]);
        pb.words.clear();
        let mut p = Push3d::new(&mut pb);
        p.unbind_cbuf0(Stage::Vertex);
        p.set_programs(&StageCode { addr: GpuPtr(0x3000), reg_count: 8 }, &StageCode { addr: GpuPtr(0x4000), reg_count: 8 });
        assert_eq!(submit(&pb), [None, None, None, None, Some((0x2000, 512))]);
        pb.words.clear();
        Push3d::new(&mut pb).unbind_cbuf0(Stage::Fragment);
        assert_eq!(submit(&pb), [None; 5]);
    }

    #[test]
    fn pitch_color_with_blocklinear_depth_is_a_class_error() {
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        dev.ensure_3d().unwrap();
        let color = Surface3d::color(dev.alloc_vram(4096, 4096).unwrap(), 16, 16, SurfaceFormat::Bgra8).unwrap();
        let depth = Surface3d::depth(dev.alloc_surface_vram(4096, 4096).unwrap(), 16, 16, 1).unwrap();
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).set_targets(&[&color], Some(&depth));
        let fence = dev.submit_3d(&pb).unwrap();
        dev.wait_fence(fence, 5000).unwrap();
        pb.words.clear();
        Push3d::new(&mut pb).clear(Some((0, [1.0; 4])), Some(1.0));
        let result = dev.submit_3d(&pb).and_then(|f| dev.wait_fence(f, 5000));
        assert!(matches!(result, Err(NvError::Mmu(_))), "the class error stops the channel");
        tx.with_hw(|hw, _| {
            assert!(hw.last_error.as_ref().is_some_and(|e| e.contains("CLASS_ERROR (0x3)")), "{:?}", hw.last_error);
            assert_eq!(hw.stats.texels_3d, 0);
        });
    }

    #[test]
    fn blocklinear_hdr_mrt_at_4k_samples_a_preceding_pass() {
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                hdr: shader.fragment_output(0, vec4f)
                pixel: shader.fragment_output(1, vec4f)
                tex: shader.texture_2d(f32)
                vertex: fn() {
                    self.vertex_pos = vec4f(self.geom.x * 2.0 - 1.0, 1.0 - self.geom.y * 2.0, 0.25, 1.0)
                }
                fragment: fn() {
                    self.hdr = self.tex.sample_nearest(vec2f(0.75, 0.75))
                    self.pixel = vec4f(0.0, 0.25, 0.5, 1.0)
                }
            }"#,
        ).unwrap();
        let (w, h) = (3840, 2160);
        let tx = SimNvTransport::new(crate::mock_hw::MockConfig { vram_size: 256 << 20, ..Default::default() });
        let mut dev = boot(&tx);
        dev.ensure_3d().unwrap();
        let mut vram = SceneVram(Vec::new());
        let src = vram.image(&mut dev, 64, 64, SurfaceFormat::Rgba16F).unwrap();
        let hdr = vram.image(&mut dev, w, h, SurfaceFormat::Rgba16F).unwrap();
        let bgra = vram.image(&mut dev, w, h, SurfaceFormat::Bgra8).unwrap();
        let depth = vram.image(&mut dev, w, h, SurfaceFormat::Depth32F).unwrap();
        assert_eq!((hdr.byte_len(), bgra.byte_len(), depth.byte_len()), (66_846_720, 33_423_360, 33_177_600));
        let mut put = |bytes: &[u8]| vram.put(&mut dev, bytes).unwrap();
        let vs = StageCode { addr: put(&bin.vertex.image()), reg_count: u32::from(bin.vertex.reg_count) };
        let fs = StageCode { addr: put(&bin.fragment.image()), reg_count: u32::from(bin.fragment.reg_count) };
        let vb = f32s(&UNIT_QUAD.concat());
        let stream = VertexStream { ptr: put(&vb), len: vb.len() as u64, stride: bin.geometry_stride(), per_instance: false };
        let tic = put(&entry_bytes(&Tic::from_surface(&src).encode().unwrap()));
        let tsc = put(&entry_bytes(&Tsc::new(TscFilter::Point, TscAddress::ClampToEdge).encode()));
        let bank = put(&bin.pack_cbuf0(&[], &[(LiveId::from_str("tex"), handle(0, 0))]).unwrap());

        // Limit shading to the far corner, past 32 MiB in the first target.
        let corner = [w - 4, h - 4, 4, 4];
        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.set_pools(tic, 1, tsc, 1);
        p.set_targets(&[&src], None);
        p.set_clear_rect([48, 48, 1, 1]);
        p.clear(Some((0, [-2.0, 0.5, 4.0, 1.0])), None);
        p.pass_barrier();
        p.set_targets(&[&hdr, &bgra], Some(&depth));
        p.set_clear_rect(corner);
        p.clear(Some((0, [0.0; 4])), Some(1.0));
        p.clear(Some((1, [0.25, 0.25, 0.0, 0.0])), None);
        p.set_raster(&RasterState { depth_test: true, depth_write: true, depth_func: Compare::Less, ..raster(w, h, Some(corner)) });
        p.set_target_blend(1, Some(Blend::ADD));
        p.set_streams(&[stream], &bin.vertex_attrs());
        p.set_programs(&vs, &fs);
        p.set_cbuf0(Stage::Fragment, bank, bin.cbuf0_bytes);
        p.draw(0, 6, 0, 2); // Equal depth rejects the second instance, including its additive output.

        let before = tx.with_hw(|hw, _| hw.stats);
        let f = dev.submit_3d(&pb).unwrap();
        dev.wait_fence(f, 5000).unwrap();
        let after = tx.with_hw(|hw, _| hw.stats);
        assert_eq!(after.ce_launches, before.ce_launches);
        assert_eq!((after.draws_3d, after.fragments_3d, after.texels_3d), (2, 32, 1 + 3 * 16 + 3 * 16));
        let mut last = |s: &Surface3d| read(&mut dev, GpuPtr(s.ptr.0 + s.texel_offset(w - 1, h - 1)), u64::from(s.format.bytes_per_texel()));
        assert_eq!(last(&hdr), [0, 0xC0, 0, 0x38, 0, 0x44, 0, 0x3C]);
        assert_eq!(last(&bgra), [128, 128, 64, 255]);
        assert_eq!(last(&depth), 0.25f32.to_le_bytes());
        vram.free(&mut dev).unwrap();
    }

    #[test]
    fn mock3d_clear_scissored_rgba8_and_depth() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        dev.ensure_3d().unwrap();
        // Seven GOBs across. The last column and bottom row of blocks include padding.
        let (w, h) = (100, 40);
        let bytes = Surface3d::blocklinear_bytes(w, h, SurfaceFormat::Rgba8);
        let (rgba_at, bgra_at) = (dev.alloc_surface_vram(bytes, 4096).unwrap(), dev.alloc_surface_vram(bytes, 4096).unwrap());
        let depth_at = dev.alloc_surface_vram(Surface3d::depth_bytes(w, h, 1), 4096).unwrap();
        let rgba = Surface3d::color_blocklinear(rgba_at, w, h, SurfaceFormat::Rgba8).unwrap();
        let bgra = Surface3d::color_blocklinear(bgra_at, w, h, SurfaceFormat::Bgra8).unwrap();
        let depth = Surface3d::depth(depth_at, w, h, 1).unwrap();
        assert_eq!((rgba.pitch, depth.pitch, depth.byte_len()), (448, 448, 7 * 3 * 1024));
        // Every byte starts as 0xEE, so what a clear did not write shows.
        for s in [&rgba, &bgra, &depth] {
            let f = dev.memset32(s.ptr, 0xEEEE_EEEE, (s.byte_len() / 4) as u32).unwrap();
            dev.wait_fence(f, 5000).unwrap();
        }
        let run = |dev: &mut NvDevice<SimNvTransport>, pb: &PushBuf| {
            let f = dev.submit_3d(pb)?;
            dev.wait_fence(f, 5000)
        };

        // (1) A full clear of colour and depth in one CLEAR_SURFACE.
        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.set_targets(&[&rgba], Some(&depth));
        p.set_raster(&raster(w, h, None));
        p.clear(Some((0, [1.0, 0.5, 0.0, 1.0])), Some(1.0));
        run(&mut dev, &pb).unwrap();
        let px = read(&mut dev, rgba.ptr, rgba.byte_len());
        let padding_intact = |bytes: &[u8]| {
            (0..48).all(|y| (0..112).all(|x| (x < w && y < h) || bytes[rgba.texel_offset(x, y) as usize..][..4] == [0xEE; 4]))
        };
        assert!((0..h).all(|y| (0..w).all(|x| px[rgba.texel_offset(x, y) as usize..][..4] == [255, 128, 0, 255])));
        assert!(padding_intact(&px), "colour clear preserved the block padding");
        let z = read(&mut dev, depth.ptr, depth.byte_len());
        let depth_at_xy = |z: &[u8], x: u32, y: u32| f32::from_le_bytes(z[depth.texel_offset(x, y) as usize..][..4].try_into().unwrap());
        assert!((0..h).all(|y| (0..w).all(|x| depth_at_xy(&z, x, y) == 1.0)), "every depth texel, through the block-linear layout");
        let written = z.chunks(4).filter(|t| *t == 1f32.to_le_bytes()).count();
        assert_eq!(written, (w * h) as usize, "the clear wrote the target's texels and none of its padding");
        assert_eq!(tx.with_hw(|hw, _| (hw.stats.clears_3d, hw.stats.texels_3d)), (1, 2 * u64::from(w * h)));

        // (2) A clear follows the clear rectangle in both targets, independent of raster scissor.
        let (sx, sy, sw, sh) = (10, 4, 50, 20);
        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.set_raster(&raster(w, h, Some([0, 0, 1, 1])));
        p.set_clear_rect([sx, sy, sw, sh]);
        p.clear(Some((0, [0.0, 0.0, 1.0, 0.25])), Some(0.5));
        run(&mut dev, &pb).unwrap();
        let px = read(&mut dev, rgba.ptr, rgba.byte_len());
        let z = read(&mut dev, depth.ptr, depth.byte_len());
        for y in 0..h {
            for x in 0..w {
                let inside = (sx..sx + sw).contains(&x) && (sy..sy + sh).contains(&y);
                let t = &px[rgba.texel_offset(x, y) as usize..][..4];
                assert_eq!(t, if inside { [0, 0, 255, 64] } else { [255, 128, 0, 255] }, "colour at ({x}, {y})");
                assert_eq!(depth_at_xy(&z, x, y), if inside { 0.5 } else { 1.0 }, "depth at ({x}, {y})");
            }
        }
        // A rectangle past the target is clipped to it. An empty one writes nothing.
        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.set_clear_rect([90, 36, 500, 500]);
        p.clear(Some((0, [1.0; 4])), None);
        p.set_clear_rect([20, 20, 0, 5]);
        p.clear(Some((0, [0.0; 4])), Some(0.0));
        run(&mut dev, &pb).unwrap();
        let after = read(&mut dev, rgba.ptr, rgba.byte_len());
        let changed = (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).filter(|&(x, y)| after[rgba.texel_offset(x, y) as usize..][..4] != px[rgba.texel_offset(x, y) as usize..][..4]).collect::<Vec<_>>();
        assert_eq!(changed.len(), 10 * 4, "the corner inside the target, nothing else");
        assert!(changed.iter().all(|&(x, y)| x >= 90 && y >= 36));
        assert!(padding_intact(&after), "the padding is still untouched");
        assert_eq!(read(&mut dev, depth.ptr, depth.byte_len()), z, "the empty clear wrote no depth");

        // (3) BGRA: the same colour, bytes B, G, R, A; and one channel alone.
        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.set_targets(&[&bgra], None);
        p.set_raster(&raster(w, h, None));
        p.clear(Some((0, [1.0, 0.5, 0.0, 1.0])), None);
        run(&mut dev, &pb).unwrap();
        let px = read_color(&mut dev, &bgra);
        assert!(px.chunks_exact(4).all(|t| t == [0, 128, 255, 255]), "bytes B, G, R, A");
        // CLEAR_SURFACE with only the R enable: red changes, the other bytes stay.
        let mut pb = PushBuf::new();
        pb.inc(0, crate::eng3d::nvce97_set_color_clear_value(0), &[0.2f32.to_bits(), 0, 0, 0]);
        pb.inc(0, crate::eng3d::NVCE97_CLEAR_SURFACE, &[crate::eng3d::NVCE97_CLEAR_SURFACE_R_ENABLE]);
        run(&mut dev, &pb).unwrap();
        let px = read_color(&mut dev, &bgra);
        assert!(px.chunks_exact(4).all(|t| t == [0, 128, 51, 255]), "only the red byte (third in BGRA) changed");

        // (4) A depth clear with no depth target, then a draw: each is refused and stops the
        // channel (a fresh device for the second).
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).clear(None, Some(0.0));
        assert!(matches!(run(&mut dev, &pb), Err(NvError::Mmu(_))), "a depth clear without a depth target stops the channel");
        assert!(tx.with_hw(|hw, _| hw.last_error.clone()).is_some_and(|e| e.contains("no depth target")));
        drop(dev);
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        dev.ensure_3d().unwrap();
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).clear(Some((0, [0.0; 4])), None);
        assert!(matches!(run(&mut dev, &pb), Err(NvError::Mmu(_))), "a clear with no target bound stops the channel");
        assert!(tx.with_hw(|hw, _| hw.last_error.clone()).is_some_and(|e| e.contains("0 bound")), "the mock assumed no target");
        drop(dev);
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        dev.ensure_3d().unwrap();
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).draw(0, 3, 0, 1);
        assert!(matches!(run(&mut dev, &pb), Err(NvError::Mmu(_))));
        let refused = tx.with_hw(|hw, _| hw.last_error.clone());
        assert!(refused.as_ref().is_some_and(|e| e.contains("no Vertex program is enabled")), "a draw with no program bound is refused by name, not with {refused:?}");
    }

    // --- Slice 6E: the viewport flip, iterated draws, float textures, and the programs' math
    // run alone on the SASS model ---

    /// The attribute words `bin`'s vertex program stores for one vertex (position first,
    /// `OUT_WORDS` of them), run alone on the SASS model with `bank` as constant bank 0 and
    /// `vertex` and `instance` as the words of its two records.
    fn run_vertex(bin: &NvDrawBinary, bank: &[u8], vertex: &[f32], instance: &[f32]) -> Vec<u32> {
        struct One<'a> {
            image: Vec<u8>,
            attrs: Vec<[u32; 4]>,
            sph: &'a makepad_os_nv_sass::sph::Sph,
            out: Vec<u32>,
        }
        impl Exec for One<'_> {
            fn read(&mut self, va: u64, dst: &mut [u8]) -> Result<(), Fault3d> {
                let at = usize::try_from(va).ok().filter(|&a| a + dst.len() <= self.image.len()).ok_or(Fault3d::Mmu(va))?;
                dst.copy_from_slice(&self.image[at..at + dst.len()]);
                Ok(())
            }
            fn write(&mut self, va: u64, _src: &[u8]) -> Result<(), Fault3d> {
                Err(Fault3d::Mmu(va))
            }
            fn ran(&mut self) {}
            fn attr_load(&mut self, _lane: u32, addr: u16) -> Result<u32, Fault3d> {
                if !self.sph.vertex_input(addr) || !(ATTR_GENERIC..ATTR_GENERIC_END).contains(&addr) {
                    return bad(format!("ALD of a[{addr:#x}]"));
                }
                let (a, lane) = (usize::from(addr - ATTR_GENERIC) / 16, usize::from(addr % 16) / 4);
                Ok(self.attrs.get(a).map_or(0, |w| w[lane]))
            }
            fn attr_store(&mut self, _lane: u32, addr: u16, value: u32) -> Result<(), Fault3d> {
                if !self.sph.vertex_output(addr) || !(ATTR_POSITION..ATTR_GENERIC_END).contains(&addr) {
                    return bad(format!("AST of a[{addr:#x}]"));
                }
                self.out[usize::from(addr - ATTR_POSITION) / 4] = value;
                Ok(())
            }
        }
        // Each attribute's lanes from its record, and 0, 0, 0, 1 past them.
        let attrs = bin
            .vertex_attrs()
            .iter()
            .map(|a| {
                let words = if a.stream == 0 { vertex } else { instance };
                core::array::from_fn(|lane| match lane < usize::from(a.lanes) {
                    true => words[usize::from(a.offset) / 4 + lane].to_bits(),
                    false if lane == 3 => 1f32.to_bits(),
                    false => 0,
                })
            })
            .collect();
        let mut env = One { image: bin.vertex.image(), attrs, sph: &bin.vertex.sph, out: vec![0; OUT_WORDS] };
        let mut sm = Sm { prog: SPH_BYTES as u64, cbuf0: bank.to_vec(), decoded: std::collections::HashMap::new(), steps: 0, budget: MOCK_STEP_BUDGET, regs: usize::from(bin.vertex.reg_count) };
        let mut t = Thread::new(sm.regs, 0);
        run_thread(&mut env, &mut sm, &mut t, [0; 3], &mut []).unwrap();
        assert_eq!(t.state, TState::Exit, "the vertex program ran to its EXIT");
        env.out
    }

    /// The position a vertex program stores, as f32.
    fn position(out: &[u32]) -> [f32; 4] {
        core::array::from_fn(|k| f32::from_bits(out[k]))
    }

    #[test]
    fn vertex_indexes_vector_array_and_runs_deep_branches() {
        let mut branch = "self.vertex_pos = self.taps.values[u32(self.geom.y)]".to_owned();
        for i in (0..20).rev() {
            branch = format!("if self.geom.x > {i}.0 {{ {branch} }} else {{ self.vertex_pos = vec4f({i}.0) }}");
        }
        let bin = splash_draw_binary(&format!(r#"
            let Taps = struct {{ values: array{{vec4f 3}} }}
            {{
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                taps: shader.uniform_buffer(Taps)
                vertex: fn() {{ {branch} }}
                fragment: fn() {{ self.pixel = vec4f(1.0) }}
            }}"#)).unwrap();
        let values = core::array::from_fn::<_, 12, _>(|i| (i as f32).to_bits());
        let bank = bin.pack_cbuf0(&[(LiveId::from_str("taps"), &values)], &[]).unwrap();
        for i in 0..20 {
            assert_eq!(position(&run_vertex(&bin, &bank, &[i as f32, 0.], &[])), [i as f32; 4]);
        }
        for i in 0..3 {
            let want = core::array::from_fn(|j| (4 * i + j) as f32);
            assert_eq!(position(&run_vertex(&bin, &bank, &[20., i as f32], &[])), want);
        }
    }

    #[test]
    fn vertex_cross_and_inverse_trig_execute_on_sass() {
        let compile = |expr: &str| splash_draw_binary(&format!(r#"{{
            geom: shader.vertex_buffer(vec4f, nil)
            vertex_pos: shader.vertex_position(vec4f)
            pixel: shader.fragment_output(0, vec4f)
            vertex: fn() {{ self.vertex_pos = {expr} }}
            fragment: fn() {{ self.pixel = vec4f(1.0) }}
        }}"#)).unwrap();
        let cross = compile("vec4f(cross(self.geom.xyz, vec3f(2.0, -3.0, 4.0)), 1.0)");
        let bank = cross.pack_cbuf0(&[], &[]).unwrap();
        assert_eq!(position(&run_vertex(&cross, &bank, &[1., 2., 3., 0.], &[])), [17., 2., -7., 1.]);
        let trig = compile("vec4f(atan2(self.geom.y, self.geom.x), acos(self.geom.z), asin(self.geom.z), atan(self.geom.w))");
        let bank = trig.pack_cbuf0(&[], &[]).unwrap();
        for i in -32..=32 {
            let z = i as f32 / 32.0;
            let v = z * 9.0;
            for (x, y) in [(1.0, z), (-1.0, z), (z, 1.0), (z, -1.0), (-0.0, z), (z, -0.0)] {
                let got = position(&run_vertex(&trig, &bank, &[x, y, z, v], &[]));
                let want = [y.atan2(x), z.acos(), z.asin(), v.atan()];
                for (a, b) in got.into_iter().zip(want) {
                    assert!((a - b).abs() < 5e-7, "{x}, {y}, {z}, {v}: {got:?} expected {want:?}");
                }
            }
        }
        for x in [0.0, -0.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
            for y in [0.0, -0.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
                let got = position(&run_vertex(&trig, &bank, &[x, y, 0.0, 0.0], &[]))[0];
                let want = y.atan2(x);
                if want.is_nan() {
                    assert!(got.is_nan());
                } else {
                    assert_eq!(got.is_sign_negative(), want.is_sign_negative());
                    assert!((got - want).abs() < 5e-7, "atan2({y}, {x}): {got} expected {want}");
                }
            }
        }
    }

    /// A Mat4 as the uniform words the host's `Mat4f` copies raw: column-major.
    fn mat_words(m: &[f32; 16]) -> Vec<u32> {
        m.iter().map(|v| v.to_bits()).collect()
    }

    /// `m * v`, column-major, in the order the lowering promises: per row
    /// `((m[0][r] v0 + m[1][r] v1) + m[2][r] v2) + m[3][r] v3`, no fused multiply-add.
    fn host_mat_vec(m: &[f32; 16], v: [f32; 4]) -> [f32; 4] {
        core::array::from_fn(|r| m[r] * v[0] + m[4 + r] * v[1] + m[8 + r] * v[2] + m[12 + r] * v[3])
    }

    fn host_mat_mat(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
        let mut out = [0f32; 16];
        for c in 0..4 {
            let col = host_mat_vec(a, [b[4 * c], b[4 * c + 1], b[4 * c + 2], b[4 * c + 3]]);
            out[4 * c..4 * c + 4].copy_from_slice(&col);
        }
        out
    }

    /// Floats for the bit-exact cases: signed zeros, subnormals, ones, and a spread of
    /// magnitudes small enough that no sum overflows.
    fn test_floats(n: usize, seed: u32) -> Vec<f32> {
        let special = [0.0f32, -0.0, 1.0e-40, -3.0e-39, f32::MIN_POSITIVE, 1.0, -1.0, 0.5];
        let mut x = seed;
        (0..n)
            .map(|k| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                if k % 5 == 0 {
                    return special[(x >> 8) as usize % special.len()];
                }
                // A mantissa and an exponent from 2^-40 to 2^40, either sign.
                let e = (x >> 24) % 81;
                f32::from_bits((x & 0x8000_0000) | (87 + e) << 23 | (x >> 1 & 0x7F_FFFF))
            })
            .collect()
    }

    #[test]
    fn mat4_uniform_words_are_column_major() {
        use makepad_script::makepad_math::{vec3f, Mat4f};
        let bin = splash_draw_binary(
            r#"
            let DrawListUniforms = struct{view_transform: mat4x4f, view_shift: vec2f, on: f32, pad2: f32}
            {
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                DrawListUniforms: shader.uniform_buffer(DrawListUniforms)
                vertex: fn() {
                    self.vertex_pos = self.DrawListUniforms.view_transform * vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
                }
                fragment: fn() { self.pixel = vec4f(1.0, 1.0, 1.0, 1.0) }
            }"#,
        )
        .unwrap();
        let list = LiveId::from_str("DrawListUniforms");
        assert_eq!(bin.uniform(list).map(|u| (u.block, u.words)), Some((block::DRAW_LIST, 16 + 4)), "a Mat4 is 16 words, then the rest of the block");
        // The host's translation keeps its offset in words 12..15: column 3.
        let t = Mat4f::translation(vec3f(3.0, 5.0, 0.0));
        assert_eq!(t.v[12..15], [3.0, 5.0, 0.0], "the host's Mat4f is column-major");
        let mut words = mat_words(&t.v);
        words.extend([0u32; 4]);
        let bank = bin.pack_cbuf0(&[(list, &words[..])], &[]).unwrap();
        assert_eq!(position(&run_vertex(&bin, &bank, &[1.0, 1.0], &[])), [4.0, 6.0, 0.0, 1.0], "a vertex at (1, 1) leaves the stage at (4, 6)");
    }

    #[test]
    fn mat4_vec4_body_matches_host_f32_bit_exact() {
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec4f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                m: shader.uniform(mat4x4f)
                vertex: fn() { self.vertex_pos = self.m * self.geom }
                fragment: fn() { self.pixel = vec4f(1.0, 1.0, 1.0, 1.0) }
            }"#,
        )
        .unwrap();
        let m = LiveId::from_str("m");
        let floats = test_floats(64 * 20, 7);
        for case in floats.chunks_exact(20) {
            let mat: [f32; 16] = case[..16].try_into().unwrap();
            let v: [f32; 4] = case[16..].try_into().unwrap();
            let bank = bin.pack_cbuf0(&[(m, &mat_words(&mat)[..])], &[]).unwrap();
            let got = position(&run_vertex(&bin, &bank, &v, &[]));
            let want = host_mat_vec(&mat, v);
            assert_eq!(got.map(f32::to_bits), want.map(f32::to_bits), "m {mat:?} * v {v:?}: {got:?}, the host {want:?}");
        }
    }

    #[test]
    fn mat4_mat4_then_vec4_matches_host_f32_bit_exact() {
        // `(P * (V * M)) * v`, as `slug_dilate` writes its transform.
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec4f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                p: shader.uniform(mat4x4f)
                v: shader.uniform(mat4x4f)
                m: shader.uniform(mat4x4f)
                vertex: fn() {
                    let t = self.p * (self.v * self.m)
                    self.vertex_pos = t * self.geom
                }
                fragment: fn() { self.pixel = vec4f(1.0, 1.0, 1.0, 1.0) }
            }"#,
        )
        .unwrap();
        let names = ["p", "v", "m"].map(LiveId::from_str);
        let floats = test_floats(64 * 52, 11);
        for case in floats.chunks_exact(52) {
            let mats: [[f32; 16]; 3] = core::array::from_fn(|k| case[16 * k..16 * k + 16].try_into().unwrap());
            let v: [f32; 4] = case[48..].try_into().unwrap();
            let words = mats.map(|m| mat_words(&m));
            let bank = bin.pack_cbuf0(&[(names[0], &words[0][..]), (names[1], &words[1][..]), (names[2], &words[2][..])], &[]).unwrap();
            let got = position(&run_vertex(&bin, &bank, &v, &[]));
            let want = host_mat_vec(&host_mat_mat(&mats[0], &host_mat_mat(&mats[1], &mats[2])), v);
            assert_eq!(got.map(f32::to_bits), want.map(f32::to_bits), "(P * (V * M)) * v of {case:?}: {got:?}, the host {want:?}");
        }
    }

    #[test]
    fn mix_and_fract_match_host_f32_bit_exact() {
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec4f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                vertex: fn() {
                    let g = self.geom
                    self.vertex_pos = vec4f(mix(g.x, g.y, g.z), fract(g.x), fract(g.w), mix(g.w, g.z, g.y))
                }
                fragment: fn() { self.pixel = vec4f(1.0, 1.0, 1.0, 1.0) }
            }"#,
        )
        .unwrap();
        let mut cases: Vec<[f32; 4]> = vec![[-2.75, 1.5, 0.25, -0.0], [-1.0e-40, 3.0, -0.5, -7.5], [123.456, -0.001, 1.0, -1.0e-3], [-0.25, 0.0, 2.0, 16777215.0], [-8388609.0, 1.0, 0.0, -0.5]];
        cases.extend(test_floats(4 * 64, 13).chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]));
        for g in cases {
            let got = position(&run_vertex(&bin, &[], &g, &[]));
            let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
            let fract = |x: f32| x - x.floor();
            let want = [mix(g[0], g[1], g[2]), fract(g[0]), fract(g[3]), mix(g[3], g[2], g[1])];
            assert_eq!(got.map(f32::to_bits), want.map(f32::to_bits), "mix and fract of {g:?}: {got:?}, the host {want:?}");
        }
        assert_eq!(position(&run_vertex(&bin, &[], &[-2.75, 0.0, 0.0, -0.5], &[]))[1..3], [0.25, 0.5], "fract of a negative is from the floor below");
    }

    #[test]
    fn tex_size_reads_bank_words_in_both_stages() {
        // The vertex stage places the quad by the texture's size (7 x 3 of an 8 x 4 target),
        // the fragment stage writes size / 8: both read (7, 3) from the bank.
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                tex: shader.texture_2d(f32)
                vertex: fn() {
                    let p = self.geom * self.tex.size() / vec2f(8.0, 4.0)
                    self.vertex_pos = vec4f(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0)
                }
                fragment: fn() {
                    let s = self.tex.size()
                    self.pixel = vec4f(s.x / 8.0, s.y / 8.0, 0.0, 1.0)
                }
            }"#,
        )
        .unwrap();
        let tex = bin.texture(LiveId::from_str("tex")).copied().unwrap();
        assert_eq!((tex.offset, tex.size_offset, bin.cbuf0_bytes), (0, Some(4), 12), "the handle, then the size's two words");
        let (w, h) = (8u32, 4u32);
        let mut s = Scene::new(bin, w, h);
        UNIT_QUAD.iter().for_each(|v| s.vertex(&[("geom", v)]));
        s.textures = vec![(LiveId::from_str("tex"), 7, 3, vec![0; 4 * 21])];
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        let frame = render(&tx, &mut dev, &s).unwrap();
        for y in 0..h {
            for x in 0..w {
                let want = if x < 7 && y < 3 { [un8(7.0 / 8.0), un8(3.0 / 8.0), 0, 255] } else { [0; 4] };
                assert_eq!(texel(&frame.rgba, w, x, y), want, "pixel ({x}, {y})");
            }
        }
    }

    #[test]
    fn viewport_flip_puts_clip_plus_y_at_top_row() {
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                vertex: fn() { self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0) }
                fragment: fn() { self.pixel = vec4f(1.0, 1.0, 1.0, 1.0) }
            }"#,
        )
        .unwrap();
        let (w, h) = (32u32, 32u32);
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        let drawn = |rgba: &[u8]| -> Vec<(u32, u32)> { (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).filter(|&(x, y)| texel(rgba, w, x, y)[3] != 0).collect() };
        // A triangle at clip y > 0, counter-clockwise with y up: rows above the middle only.
        let up = [[-0.75f32, 0.125], [0.75, 0.125], [0.0, 0.875]];
        let mut s = Scene::new(bin.clone(), w, h);
        up.iter().for_each(|v| s.vertex(&[("geom", v)]));
        let frame = render(&tx, &mut dev, &s).unwrap();
        let px = drawn(&frame.rgba);
        assert!(px.len() > 50 && px.iter().all(|&(_, y)| y < h / 2), "clip y > 0 is the upper half: {} pixels, lowest row {:?}", px.len(), px.iter().map(|p| p.1).max());
        assert!(px.iter().any(|&(_, y)| y < 4), "clip y = 0.875 is near the top row");
        // The scissor still cuts in top-left pixels. The clear is scissored too: a fresh
        // device, so the rest of the target is the zeroed memory of a first allocation.
        s.scissor = Some([0, 0, 32, 6]);
        let fresh = SimNvTransport::default();
        let cut = drawn(&render(&fresh, &mut boot(&fresh), &s).unwrap().rgba);
        assert!(!cut.is_empty() && cut.iter().all(|&(_, y)| y < 6) && cut.len() < px.len(), "a scissor of the top six rows keeps the triangle's top");
        // Front faces are counter-clockwise with y up (on the screen too): culling the back
        // keeps that triangle and drops its reverse, by index as by array.
        s.scissor = None;
        s.cull = Cull::Back;
        s.indices = Some((vec![0, 1, 2], false, 0));
        assert_eq!(drawn(&render(&tx, &mut dev, &s).unwrap().rgba), px, "the front face drawn by index");
        s.indices = Some((vec![0, 2, 1], false, 0));
        assert!(drawn(&render(&tx, &mut dev, &s).unwrap().rgba).is_empty(), "the back-facing indexed triangle is culled");
    }

    #[test]
    fn iterate_draw_matches_per_instance_draws() {
        // 300 blended quads overlapping in order: one iterated draw of 300 instances, and 300
        // draws of one, give the same picture.
        let (w, h) = (64u32, 48u32);
        let mut s = Scene::new(splash_draw_binary(QUADS).unwrap(), w, h);
        [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]].iter().for_each(|v: &[f32; 2]| s.vertex(&[("geom", v)]));
        for k in 0..300u32 {
            let (x, y) = ((k * 7 % 56) as f32 / w as f32, (k * 5 % 40) as f32 / h as f32);
            let tint = [(k % 3) as f32 * 0.5, (k % 5) as f32 * 0.25, (k % 7) as f32 / 6.0, 0.5];
            s.instance(&[("rect", &[x, y, 8.0 / w as f32, 8.0 / h as f32]), ("tint", &tint)]);
        }
        s.uniforms = vec![(LiveId::from_str("gain"), vec![8f32.to_bits()]), (LiveId::from_str("cut"), vec![1f32.to_bits()])];
        s.blend = Some(Blend::PREMUL_OVER);
        s.clear = [0.0, 0.0, 0.0, 1.0];
        s.indices = Some((vec![0, 1, 2, 0, 2, 3], false, 0));
        s.instances = 300;
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        let one = render(&tx, &mut dev, &s).unwrap();
        s.runs = (0..300).map(|k| (k, 1)).collect();
        let many = render(&tx, &mut dev, &s).unwrap();
        assert_same(&one.rgba, &many.rgba, w, "one iterated draw and 300 draws of one");
        assert_eq!((one.stats.draws_3d, one.stats.fragments_3d), (many.stats.draws_3d, many.stats.fragments_3d));
        assert_eq!(one.stats.draws_3d, 300, "an instance a draw in the counters");
        assert!(one.rgba.chunks(4).collect::<std::collections::HashSet<_>>().len() > 50, "a picture of many colours");
        // The iterated draw is 9 words however many instances it has.
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).draw_indexed(0, 6, false, 0, 300);
        assert_eq!(pb.words.len(), 9);
    }

    #[test]
    fn rgba32f_point_sample_is_raw_floats() {
        // A 2 x 1 float texture, each texel drawn over one pixel of a 2 x 1 float target:
        // the eight floats come back bit for bit, a subnormal, a negative zero and values
        // past 1 included.
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec2f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                tex: shader.texture_2d(f32)
                uv: shader.varying(vec2f)
                vertex: fn() {
                    self.uv = self.geom
                    self.vertex_pos = vec4f(self.geom.x * 2.0 - 1.0, 1.0 - self.geom.y * 2.0, 0.0, 1.0)
                }
                fragment: fn() { self.pixel = self.tex.sample_nearest(self.uv) }
            }"#,
        )
        .unwrap();
        assert_eq!(bin.texture(LiveId::from_str("tex")).map(|t| t.filter), Some(TscFilter::Point));
        let texels = [1.5f32, -0.0, 1.0e-40, 65504.25, -3.75, 0.1, 1.0e30, -1.0e-30];
        let mut s = Scene::new(bin, 2, 1);
        UNIT_QUAD.iter().for_each(|v| s.vertex(&[("geom", v)]));
        s.textures = vec![(LiveId::from_str("tex"), 2, 1, texels.iter().flat_map(|v| v.to_le_bytes()).collect())];
        (s.float_target, s.float_textures) = (true, true);
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        let frame = render(&tx, &mut dev, &s).unwrap();
        let got: Vec<u32> = frame.rgba[..32].chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
        assert_eq!(got, texels.map(f32::to_bits), "the texels as stored");
    }

    #[test]
    fn eng3d_blend_add_and_max_rasterize_exact() {
        let bin = splash_draw_binary(
            r#"{
                geom: shader.vertex_buffer(vec2f, nil)
                rect: shader.instance(vec4f)
                tint: shader.instance(vec4f)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                color: shader.varying(vec4f)
                vertex: fn() {
                    let p = self.rect.xy + self.geom * self.rect.zw
                    self.color = self.tint
                    self.vertex_pos = vec4f(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0)
                }
                fragment: fn() { self.pixel = self.color }
            }"#,
        )
        .unwrap();
        let (w, h) = (8u32, 8u32);
        let c1 = [0.6f32, 0.2, 0.8, 0.5];
        let c2 = [0.7f32, 0.5, 0.3, 0.75];
        let px1 = c1.map(un8);
        let px2 = c2.map(un8);
        let add_px: [u8; 4] = core::array::from_fn(|k| un8(c2[k] + f32::from(px1[k]) / 255.0));
        let max_px: [u8; 4] = core::array::from_fn(|k| un8(c2[k].max(f32::from(px1[k]) / 255.0)));
        let premul_px = over(px1, c2);
        assert_eq!(add_px, [255, 179, 255, 255], "ADD saturates R, B, and A");
        assert_eq!(max_px, [179, 128, 204, 191], "MAX takes per-channel maximum");

        let cases: &[(&str, Option<Blend>, [u8; 4])] = &[
            ("NONE", None, px2),
            ("PREMUL_OVER", Some(Blend::PREMUL_OVER), premul_px),
            ("ADD", Some(Blend::ADD), add_px),
            ("MAX", Some(Blend::MAX), max_px),
        ];
        let tx = SimNvTransport::default();
        let mut dev = boot(&tx);
        for &(name, blend, expected_overlap) in cases {
            let mut s = Scene::new(bin.clone(), w, h);
            UNIT_QUAD.iter().for_each(|v| s.vertex(&[("geom", v)]));
            // Quad 1 covers x = 0..6, Quad 2 covers x = 2..8 (overlap x = 2..6).
            s.instance(&[("rect", &[0.0, 0.0, 6.0 / 8.0, 1.0]), ("tint", &c1)]);
            s.instance(&[("rect", &[2.0 / 8.0, 0.0, 6.0 / 8.0, 1.0]), ("tint", &c2)]);
            s.instances = 2;
            s.blend = blend;
            s.clear = [0.0, 0.0, 0.0, 0.0];
            let frame = render(&tx, &mut dev, &s).unwrap();
            for y in 0..h {
                for x in 0..w {
                    let want = if x < 2 {
                        px1
                    } else if x < 6 {
                        expected_overlap
                    } else {
                        px2
                    };
                    assert_eq!(texel(&frame.rgba, w, x, y), want, "{name} pixel ({x}, {y})");
                }
            }
        }
    }
}
