#![forbid(unsafe_code)]

//! 2D canvases whose pixels live on the GPU.
//!
//! A canvas has one texture of its own that holds its pixels from one batch to the next; the
//! presentation ring only ever receives copies of it, so rotating the ring loses nothing and
//! nothing is read back to draw again. Draws are render passes of this device: a rectangle or
//! an image through the op's transform, two-plane Y'CbCr pictures converted as they are
//! sampled, and `filter` chains run in order through intermediates.
//!
//! The texture holds what a CPU canvas uploads as it is (straight alpha) until the first draw
//! that blends, and colour times alpha from then on; a whole-canvas upload goes back.
//!
//! Whether script may read a canvas belongs to the canvas, not to its pixels: a taint stays
//! through resizes and lasts until the surface is destroyed.

use std::collections::{HashMap, HashSet};

use makepad_hal::types::{format as hal_fmt, readback, texture_handle, Id as HalId};
use makepad_web_types::gpu::GpuCanvas2dVideo;
use makepad_web_types::media::{Nv12Conversion, VideoFrameBacking, VideoPixelLayout};
use makepad_web_types::{
    FilterOp, GpuBlendComponent, GpuBlendFactor, GpuBlendState, GpuBufferDesc, GpuBufferId, GpuBufferUsage,
    GpuCanvas2dClip, GpuCanvas2dDraw, GpuCanvas2dOp, GpuCanvas2dSource, GpuColorAttachment, GpuColorTargetState,
    GpuColorWrite, GpuCommand, GpuCompositeOp, GpuCullMode, GpuDevice, GpuError, GpuFilterMode, GpuFrontFace, GpuLoadOp,
    GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderPipelineId, GpuRenderTarget,
    GpuResourceBinding, GpuSamplerDesc, GpuShaderId, GpuStoreOp, GpuSurfaceId, GpuTexDataLayout, GpuTextureAspect,
    GpuTextureCopyEndpoint, GpuTextureCopyOp, GpuTextureDesc, GpuTextureFormat, GpuTextureId, GpuTextureUsage,
    GpuTextureViewDimension, GpuTextureWriteDst, GpuUnpackColor, GpuUploadChannels, SurfacePlaneLayout,
    VideoTextureUploadDesc,
};

use crate::host_frames::{HostFrame, HostFrameKey, SurfaceRead, YuvColor};
use crate::texture::TextureEntry;
use crate::HalGpuDevice;

/// Traffic and memory of a device's 2D canvases.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Canvas2dStats {
    pub passes: u64,
    pub draws: u64,
    /// Texels that came from CPU memory.
    pub put_texels: u64,
    /// Texels read back into CPU memory.
    pub read_texels: u64,
    /// Host frames a draw or an upload sampled.
    pub frames_sampled: u64,
    /// Bytes of the canvases' own pixels.
    pub backing_bytes: u64,
    /// Bytes of the intermediates kept for filters and copies.
    pub scratch_bytes: u64,
    /// Readers of host frames held until the GPU work that samples them is done.
    pub pending_reads: usize,
}

/// A two-plane Y'CbCr picture in textures of the device: 8-bit codes in `R8Unorm` and
/// `Rg8Unorm`, or 10-bit codes in the high bits of `R16Uint` and `Rg16Uint`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanarPicture {
    pub luma: GpuTextureId,
    pub chroma: GpuTextureId,
    pub layout: SurfacePlaneLayout,
    pub color: YuvColor,
}

struct Backing {
    texture: GpuTextureId,
    width: u32,
    height: u32,
    format: GpuTextureFormat,
    /// `alpha: false`: alpha is one for good, and what is drawn sits on black.
    opaque: bool,
    premultiplied: bool,
    /// Nothing but the initial clear is in it.
    blank: bool,
}

struct Scratch {
    texture: GpuTextureId,
    width: u32,
    height: u32,
    format: GpuTextureFormat,
    busy: bool,
    used: bool,
}

struct Kit {
    draw: GpuShaderId,
    deep: GpuShaderId,
    post: GpuShaderId,
    under: GpuShaderId,
    uniforms: GpuBufferId,
    blank: GpuTextureId,
    pipelines: HashMap<PipeKey, GpuRenderPipelineId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Entry { Draw, Deep, Half, Blur, Matrix, Alpha, Up, Present, Under }

type Blend = Option<(GpuBlendFactor, GpuBlendFactor)>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PipeKey {
    entry: Entry,
    blend: Blend,
    format: GpuTextureFormat,
    /// Whether the pass writes alpha: an opaque canvas keeps its own.
    alpha: bool,
}

#[derive(Default)]
pub(crate) struct Canvas2d {
    kit: Option<Kit>,
    backings: HashMap<GpuSurfaceId, Backing>,
    /// Canvases something script may not read was drawn into.
    tainted: HashSet<GpuSurfaceId>,
    scratch: Vec<Scratch>,
    imports: HashMap<HostFrameKey, [HalId; 2]>,
    retirements_seen: u64,
    stats: Canvas2dStats,
}

/// What a draw samples.
#[derive(Clone, Copy)]
struct Source {
    planes: [GpuTextureId; 2],
    /// 1 straight alpha, 2 colour times alpha, 3 opaque, 4 two-plane Y'CbCr,
    /// 5 NV12 with the decoder's byte conversion.
    kind: f32,
    size: [f32; 2],
    chroma: [f32; 2],
    rows: [[f32; 4]; 3],
    /// 10-bit codes in integer textures.
    deep: bool,
    flip_y: bool,
    clean: bool,
}

/// One slot of the uniform buffer a draw reads.
const SLOT: usize = 256;
/// Draws of one pass.
const SLOTS: usize = 64;
const IDENTITY: [f32; 6] = [1., 0., 0., 1., 0., 0.];

/// Consecutive plain draws onto one canvas: one render pass.
struct Batch {
    commands: Vec<GpuRenderPassCmd>,
    uniforms: Vec<u8>,
    /// Texture ids standing for host planes until the pass ran.
    borrowed: Vec<GpuTextureId>,
    reads: Vec<SurfaceRead>,
}

const VERTEX: &str = "
@vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    return vec4<f32>(f32(i32(vi & 1u) * 4 - 1), f32(i32(vi >> 1u) * 4 - 1), 0.0, 1.0);
}
";

const DRAW_HEAD: &str = "
struct U {
    inv: vec4<f32>,
    shift: vec4<f32>,
    dst: vec4<f32>,
    src: vec4<f32>,
    size: vec4<f32>,
    color: vec4<f32>,
    y0: vec4<f32>,
    y1: vec4<f32>,
    y2: vec4<f32>,
    cfg: vec4<f32>,
    emit: vec4<f32>,
};
@group(0) @binding(0) var<uniform> u: U;
";

/// Colour times alpha of the source at `p`, in source pixels.
const PICK_FLOAT: &str = "
@group(0) @binding(1) var tex0: texture_2d<f32>;
@group(0) @binding(2) var tex1: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;
fn pick(p: vec2<f32>) -> vec4<f32> {
    let uv = p / u.size.xy;
    let a = textureSampleLevel(tex0, samp, uv, 0.0);
    let b = textureSampleLevel(tex1, samp, uv, 0.0);
    if (u.cfg.x > 4.5) {
        let code = floor(vec3<f32>(a.r, b.r, b.g) * 255.0 + vec3<f32>(0.5, 0.5, 0.5));
        let v = vec4<f32>(code, 1.0);
        let rgb = floor(vec3<f32>(dot(u.y0, v), dot(u.y1, v), dot(u.y2, v)) / 256.0);
        return vec4<f32>(rgb / 255.0, 1.0);
    }
    if (u.cfg.x > 3.5) {
        let c = vec4<f32>(a.r, b.r, b.g, 1.0);
        return vec4<f32>(dot(u.y0, c), dot(u.y1, c), dot(u.y2, c), 1.0);
    }
    if (u.cfg.x > 2.5) { return vec4<f32>(a.rgb, 1.0); }
    if (u.cfg.x > 1.5) { return a; }
    return vec4<f32>(a.rgb * a.a, a.a);
}
";

/// The same of 10-bit codes: each plane is loaded and filtered here, as integer textures
/// have no sampler.
const PICK_DEEP: &str = "
@group(0) @binding(1) var tex0: texture_2d<u32>;
@group(0) @binding(2) var tex1: texture_2d<u32>;
fn luma(p: vec2<i32>) -> f32 {
    let hi = vec2<i32>(u.size.xy) - vec2<i32>(1, 1);
    return f32(textureLoad(tex0, clamp(p, vec2<i32>(0, 0), hi), 0).r >> 6u) / 1023.0;
}
fn chroma(p: vec2<i32>) -> vec2<f32> {
    let hi = vec2<i32>(u.size.zw) - vec2<i32>(1, 1);
    let v = textureLoad(tex1, clamp(p, vec2<i32>(0, 0), hi), 0);
    return vec2<f32>(f32(v.r >> 6u), f32(v.g >> 6u)) / 1023.0;
}
fn pick(p: vec2<f32>) -> vec4<f32> {
    let pc = p * u.size.zw / u.size.xy;
    var y = luma(vec2<i32>(floor(p)));
    var c = chroma(vec2<i32>(floor(pc)));
    if (u.cfg.y > 0.5) {
        let f = p - vec2<f32>(0.5, 0.5);
        let i = vec2<i32>(floor(f));
        let w = f - floor(f);
        y = mix(mix(luma(i), luma(i + vec2<i32>(1, 0)), w.x), mix(luma(i + vec2<i32>(0, 1)), luma(i + vec2<i32>(1, 1)), w.x), w.y);
        let fc = pc - vec2<f32>(0.5, 0.5);
        let ic = vec2<i32>(floor(fc));
        let wc = fc - floor(fc);
        c = mix(mix(chroma(ic), chroma(ic + vec2<i32>(1, 0)), wc.x), mix(chroma(ic + vec2<i32>(0, 1)), chroma(ic + vec2<i32>(1, 1)), wc.x), wc.y);
    }
    let v = vec4<f32>(y, c.x, c.y, 1.0);
    return vec4<f32>(dot(u.y0, v), dot(u.y1, v), dot(u.y2, v), 1.0);
}
";

/// A rectangle of the op's space, filled or showing the source, edges antialiased by their
/// distance in device pixels. `cfg.w` above zero writes texels for an upload instead.
const DRAW_BODY: &str = "
fn lin(v: vec3<f32>) -> vec3<f32> {
    let lo = v / 12.92;
    let hi = pow((v + vec3<f32>(0.055, 0.055, 0.055)) / 1.055, vec3<f32>(2.4, 2.4, 2.4));
    return select(hi, lo, v <= vec3<f32>(0.04045, 0.04045, 0.04045));
}
fn enc(v: vec3<f32>) -> vec3<f32> {
    let lo = v * 12.92;
    let hi = 1.055 * pow(v, vec3<f32>(1.0 / 2.4, 1.0 / 2.4, 1.0 / 2.4)) - vec3<f32>(0.055, 0.055, 0.055);
    return select(hi, lo, v <= vec3<f32>(0.0031308, 0.0031308, 0.0031308));
}
fn to_p3(v: vec3<f32>) -> vec3<f32> {
    let l = lin(v);
    let m = vec3<f32>(
        dot(vec3<f32>(0.8224621, 0.1775380, 0.0), l),
        dot(vec3<f32>(0.0331941, 0.9668058, 0.0), l),
        dot(vec3<f32>(0.0170827, 0.0723974, 0.9105199), l));
    return enc(clamp(m, vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0)));
}
@fragment fn fs_draw(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pos.xy + u.emit.xy;
    let l = vec2<f32>(u.inv.x * p.x + u.inv.z * p.y + u.shift.x, u.inv.y * p.x + u.inv.w * p.y + u.shift.y);
    let q = l - u.dst.xy;
    let edge = min(min(q.x, u.dst.z - q.x) * u.shift.z, min(q.y, u.dst.w - q.y) * u.shift.w);
    let cover = clamp(edge + 0.5, 0.0, 1.0);
    var c = vec4<f32>(u.color.rgb * u.color.a, u.color.a);
    if (u.cfg.x > 0.5) {
        var t = q / u.dst.zw;
        if (u.cfg.z > 0.5) { t.y = 1.0 - t.y; }
        let far = u.src.xy + u.src.zw;
        let lo = min(u.src.xy, far) + vec2<f32>(0.5, 0.5);
        let hi = max(max(u.src.xy, far) - vec2<f32>(0.5, 0.5), lo);
        let s = clamp(u.src.xy + t * u.src.zw, lo, hi);
        c = clamp(pick(s), vec4<f32>(0.0, 0.0, 0.0, 0.0), vec4<f32>(1.0, 1.0, 1.0, 1.0)) * u.color.a;
    }
    if (u.cfg.w < 0.5) { return c * cover; }
    var o = c;
    if (o.a > 0.0) { o = vec4<f32>(o.rgb / o.a, o.a); }
    if (u.emit.w > 0.5) { o = vec4<f32>(to_p3(o.rgb), o.a); }
    if (u.cfg.w > 1.5) { o = vec4<f32>(o.rgb * o.a, o.a); }
    if (u.color.r > 0.5) { o = vec4<f32>(lin(o.rgb), o.a); }
    let ch = u.emit.z;
    if (ch > 5.5) { return vec4<f32>(o.r, o.r, o.r, o.a); }
    if (ch > 4.5) { return vec4<f32>(o.r, o.r, o.r, 1.0); }
    if (ch > 3.5) { return vec4<f32>(0.0, 0.0, 0.0, o.a); }
    if (ch > 2.5) { return vec4<f32>(o.r, 0.0, 0.0, 1.0); }
    if (ch > 1.5) { return vec4<f32>(o.r, o.g, 0.0, 1.0); }
    if (ch > 0.5) { return vec4<f32>(o.rgb, 1.0); }
    return o;
}
";

/// Steps on an intermediate, whose pixels are colour times alpha. `view.xy` is the part of
/// the source that holds pixels, `view.zw` what turns an output pixel into a source one.
const POST_HEAD: &str = "
struct P {
    view: vec4<f32>,
    kernel: vec4<f32>,
    m0: vec4<f32>,
    m1: vec4<f32>,
    m2: vec4<f32>,
    m3: vec4<f32>,
    m4: vec4<f32>,
    tint: vec4<f32>,
    cfg: vec4<f32>,
    view2: vec4<f32>,
};
@group(0) @binding(0) var<uniform> u: P;
@group(0) @binding(1) var tex: texture_2d<f32>;
fn texel(p: vec2<i32>) -> vec4<f32> {
    if (p.x < 0 || p.y < 0 || p.x >= i32(u.view.x) || p.y >= i32(u.view.y)) { return vec4<f32>(0.0, 0.0, 0.0, 0.0); }
    return textureLoad(tex, p, 0);
}
fn at(pos: vec4<f32>) -> vec2<i32> { return vec2<i32>(floor(pos.xy + u.view.zw)); }
";

/// `fs_half` averages two by two, `fs_blur` is one direction of a Gaussian, `fs_up` reads a
/// halved picture back at full size. `fs_present` turns a canvas's pixels into the other
/// reading: straight alpha into colour times alpha with `cfg.x` set, back without.
const POST_BODY: &str = "
@fragment fn fs_half(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let c = at(pos) * 2;
    return (texel(c) + texel(c + vec2<i32>(1, 0)) + texel(c + vec2<i32>(0, 1)) + texel(c + vec2<i32>(1, 1))) * 0.25;
}
@fragment fn fs_blur(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let c = at(pos);
    let dir = vec2<i32>(u.kernel.xy);
    let radius = i32(u.kernel.w);
    var sum = texel(c);
    var norm = 1.0;
    for (var i = 1; i <= radius; i = i + 1) {
        let w = exp(-0.5 * f32(i * i) / (u.kernel.z * u.kernel.z));
        sum = sum + (texel(c + dir * i) + texel(c - dir * i)) * w;
        norm = norm + 2.0 * w;
    }
    return sum / norm;
}
@fragment fn fs_matrix(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = texel(at(pos));
    var s = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    if (p.a > 0.0) { s = vec4<f32>(p.rgb / p.a, p.a); }
    let o = clamp(vec4<f32>(dot(u.m0, s), dot(u.m1, s), dot(u.m2, s), dot(u.m3, s)) + u.m4,
        vec4<f32>(0.0, 0.0, 0.0, 0.0), vec4<f32>(1.0, 1.0, 1.0, 1.0));
    return vec4<f32>(o.rgb * o.a, o.a);
}
@fragment fn fs_alpha(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let a = texel(at(pos) - vec2<i32>(u.cfg.zw)).a;
    return vec4<f32>(a, a, a, a);
}
@fragment fn fs_up(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let q = (pos.xy + u.view.zw) / u.cfg.x - vec2<f32>(0.5, 0.5);
    let i = vec2<i32>(floor(q));
    let w = q - floor(q);
    let v = mix(mix(texel(i), texel(i + vec2<i32>(1, 0)), w.x), mix(texel(i + vec2<i32>(0, 1)), texel(i + vec2<i32>(1, 1)), w.x), w.y);
    return v * u.cfg.y;
}
@fragment fn fs_present(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = texel(at(pos));
    if (u.cfg.x > 0.5) { return vec4<f32>(p.rgb * p.a, p.a); }
    if (p.a <= 0.0) { return vec4<f32>(0.0, 0.0, 0.0, 0.0); }
    return vec4<f32>(p.rgb / p.a, p.a);
}
";

/// The picture over its own tinted, blurred shadow.
const UNDER_BODY: &str = "
@group(0) @binding(2) var tex2: texture_2d<f32>;
fn mask(p: vec2<i32>) -> f32 {
    if (p.x < 0 || p.y < 0 || p.x >= i32(u.view2.x) || p.y >= i32(u.view2.y)) { return 0.0; }
    return textureLoad(tex2, p, 0).a;
}
@fragment fn fs_under(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let src = texel(at(pos));
    let q = (pos.xy + u.view.zw) / u.view2.z - vec2<f32>(0.5, 0.5);
    let i = vec2<i32>(floor(q));
    let w = q - floor(q);
    let a = mix(mix(mask(i), mask(i + vec2<i32>(1, 0)), w.x), mix(mask(i + vec2<i32>(0, 1)), mask(i + vec2<i32>(1, 1)), w.x), w.y) * u.tint.a;
    return src + vec4<f32>(u.tint.rgb * a, a) * (1.0 - src.a);
}
";

fn unsupported<T>(what: &str) -> Result<T, GpuError> { Err(GpuError::Unsupported(what.into())) }
fn invalid<T>(what: &str) -> Result<T, GpuError> { Err(GpuError::Validation(what.into())) }

/// The source and destination fractions of a Porter-Duff operator on colour times alpha.
/// The blend modes read the destination in the shader, which no pass here does.
fn blend_of(op: GpuCompositeOp) -> Result<(GpuBlendFactor, GpuBlendFactor), GpuError> {
    use GpuBlendFactor::*;
    use GpuCompositeOp as Op;
    Ok(match op {
        Op::SourceOver => (One, OneMinusSrcAlpha),
        Op::SourceIn => (DstAlpha, Zero),
        Op::SourceOut => (OneMinusDstAlpha, Zero),
        Op::SourceAtop => (DstAlpha, OneMinusSrcAlpha),
        Op::DestinationOver => (OneMinusDstAlpha, One),
        Op::DestinationIn => (Zero, SrcAlpha),
        Op::DestinationOut => (Zero, OneMinusSrcAlpha),
        Op::DestinationAtop => (OneMinusDstAlpha, SrcAlpha),
        Op::Lighter => (One, One),
        Op::Copy => (One, Zero),
        Op::Xor => (OneMinusDstAlpha, OneMinusSrcAlpha),
        Op::Clear => (Zero, Zero),
        _ => return unsupported("blend mode on a GPU canvas"),
    })
}

/// Whether a transparent source pixel changes the destination: the op then composites over
/// the whole clip, not only under its shape.
fn unbounded(op: GpuCompositeOp) -> bool {
    use GpuCompositeOp as Op;
    matches!(op, Op::SourceIn | Op::SourceOut | Op::DestinationIn | Op::DestinationAtop | Op::Copy | Op::Clear)
}

fn inverse([a, b, c, d, e, f]: [f32; 6]) -> Option<[f32; 6]> {
    let det = a * d - b * c;
    let m = [d / det, -b / det, -c / det, a / det, (c * f - d * e) / det, (b * e - a * f) / det];
    m.iter().all(|v| v.is_finite()).then_some(m)
}

fn map([a, b, c, d, e, f]: [f32; 6], x: f32, y: f32) -> (f32, f32) { (a * x + c * y + e, b * x + d * y + f) }

/// `[x, y, w, h]` with a positive size; `None` when it has none.
fn positive([x, y, w, h]: [f32; 4]) -> Option<[f32; 4]> {
    if ![x, y, w, h].iter().all(|v| v.is_finite()) || w == 0.0 || h == 0.0 { return None; }
    Some([x.min(x + w), y.min(y + h), w.abs(), h.abs()])
}

/// The device pixels a rectangle of the op's space touches, as `[left, top, right, bottom]`.
fn device_bounds(transform: [f32; 6], [x, y, w, h]: [f32; 4]) -> [f32; 4] {
    let corners = [map(transform, x, y), map(transform, x + w, y), map(transform, x, y + h), map(transform, x + w, y + h)];
    let fold = |pick: fn(&(f32, f32)) -> f32, min: bool| corners.iter().map(pick)
        .fold(if min { f32::INFINITY } else { f32::NEG_INFINITY }, |a, b| if min { a.min(b) } else { a.max(b) });
    [fold(|p| p.0, true) - 0.5, fold(|p| p.1, true) - 0.5, fold(|p| p.0, false) + 0.5, fold(|p| p.1, false) + 0.5]
}

/// Whole pixels of `bounds` inside `[x, y, w, h]`; `None` when there are none.
fn scissor_of(bounds: [f32; 4], [cx, cy, cw, ch]: [u32; 4]) -> Option<[u32; 4]> {
    let l = bounds[0].floor().max(cx as f32);
    let t = bounds[1].floor().max(cy as f32);
    let r = bounds[2].ceil().min((cx + cw) as f32);
    let b = bounds[3].ceil().min((cy + ch) as f32);
    (r > l && b > t).then(|| [l as u32, t as u32, (r - l) as u32, (b - t) as u32])
}

/// The device pixels, as `[left, top, right, bottom]`, that a rectangle covers exactly; `None`
/// when it covers part of one.
fn whole_pixels(transform: [f32; 6], rect: [f32; 4]) -> Option<[f32; 4]> {
    if transform[1] != 0.0 || transform[2] != 0.0 { return None; }
    let b = device_bounds(transform, rect);
    let edges = [b[0] + 0.5, b[1] + 0.5, b[2] - 0.5, b[3] - 0.5];
    edges.iter().all(|v| (v - v.round()).abs() < 1e-4).then(|| edges.map(f32::round))
}

fn floats(values: &[f32]) -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() }

fn blank_source(blank: GpuTextureId) -> Source {
    Source { planes: [blank; 2], kind: 0.0, size: [1.0; 2], chroma: [1.0; 2], rows: [[0.0; 4]; 3], deep: false, flip_y: false, clean: true }
}

/// One record of the `U` block.
#[allow(clippy::too_many_arguments)]
fn draw_record(transform: [f32; 6], dst: [f32; 4], src: [f32; 4], source: &Source, color: [f32; 4], smoothing: bool,
    flip_y: bool, out: f32, emit: [f32; 4]) -> Option<Vec<u8>> {
    let inv = inverse(transform)?;
    let scale = [transform[0].hypot(transform[1]), transform[2].hypot(transform[3])];
    let mut record = floats(&[
        inv[0], inv[1], inv[2], inv[3],
        inv[4], inv[5], scale[0], scale[1],
        dst[0], dst[1], dst[2], dst[3],
        src[0], src[1], src[2], src[3],
        source.size[0], source.size[1], source.chroma[0], source.chroma[1],
        color[0], color[1], color[2], color[3],
    ]);
    for row in source.rows { record.extend(floats(&row)); }
    record.extend(floats(&[source.kind, f32::from(u8::from(smoothing)), f32::from(u8::from(flip_y)), out]));
    record.extend(floats(&emit));
    record.resize(SLOT, 0);
    Some(record)
}

/// The margin a filter chain reaches beyond what it filters, in pixels.
fn reach(filters: &[FilterOp]) -> f32 {
    filters.iter().map(|f| match *f {
        FilterOp::Blur(sigma) => (sigma * 3.0).ceil(),
        FilterOp::DropShadow { offset, blur, .. } => (blur * 3.0).ceil() + offset.x.abs().max(offset.y.abs()).ceil(),
        FilterOp::ColorMatrix(_) => 0.0,
    }).sum()
}

/// How often a picture is halved before a Gaussian of `sigma` runs on it, and the deviation
/// left for that pass: at most a dozen taps a side, whatever the blur.
fn blur_plan(sigma: f32) -> (u32, f32) {
    let levels = if sigma >= 4.0 { (sigma / 2.0).log2().floor() as u32 } else { 0 };
    let scale = (1u32 << levels) as f32;
    // Halving and reading back at full size each widen the picture a little themselves.
    let own = 0.25 * (scale * scale - 1.0);
    (levels, (sigma * sigma - own).max(0.25).sqrt() / scale)
}

impl HalGpuDevice {
    pub fn canvas2d_stats(&self) -> Canvas2dStats {
        let bytes = |id: &GpuTextureId| self.textures.get(id).map_or(0, |t| t.bytes);
        Canvas2dStats {
            backing_bytes: self.canvas2d.backings.values().map(|b| bytes(&b.texture)).sum(),
            scratch_bytes: self.canvas2d.scratch.iter().map(|s| bytes(&s.texture)).sum(),
            pending_reads: self.session.pending_reads(),
            ..self.canvas2d.stats
        }
    }

    /// Whether everything drawn into a 2D canvas may be read by its origin; `None` for a
    /// surface no 2D op has touched.
    pub fn canvas2d_origin_clean(&self, target: GpuSurfaceId) -> Option<bool> {
        if self.canvas2d.tainted.contains(&target) { return Some(false); }
        self.canvas2d.backings.contains_key(&target).then_some(true)
    }

    pub(crate) fn canvas2d_forget(&mut self) { self.canvas2d = Canvas2d::default(); }

    /// The canvas is gone, and its taint with it.
    pub(crate) fn canvas2d_destroy(&mut self, target: GpuSurfaceId) {
        self.canvas2d.tainted.remove(&target);
        self.canvas2d_drop(target);
    }

    /// The canvas's pixels go away with its size; its taint stays.
    pub(crate) fn canvas2d_drop(&mut self, target: GpuSurfaceId) {
        if let Some(backing) = self.canvas2d.backings.remove(&target) { self.destroy_texture(backing.texture); }
        if self.canvas2d.backings.is_empty() {
            for scratch in std::mem::take(&mut self.canvas2d.scratch) { self.destroy_texture(scratch.texture); }
        }
    }

    fn canvas2d_kit(&mut self) -> Result<(), GpuError> {
        if self.canvas2d.kit.is_some() { return Ok(()); }
        // A headless session draws nothing: it says so rather than answering with no pixels.
        if !self.supports_canvas2d() { return unsupported("GPU canvas 2D"); }
        let module = |dev: &mut Self, parts: &[&str]| dev.compile_wgsl_module(&parts.concat()).map(|(id, _)| id);
        let draw = module(self, &[VERTEX, DRAW_HEAD, PICK_FLOAT, DRAW_BODY])?;
        let deep = module(self, &[VERTEX, DRAW_HEAD, PICK_DEEP, DRAW_BODY])?;
        let post = module(self, &[VERTEX, POST_HEAD, POST_BODY])?;
        let under = module(self, &[VERTEX, POST_HEAD, UNDER_BODY])?;
        let uniforms = self.create_buffer(GpuBufferDesc {
            size: (SLOT * SLOTS) as u64, usage: GpuBufferUsage::UNIFORM.union(GpuBufferUsage::COPY_DST), label: None,
        })?;
        let usage = GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST);
        let blank = self.create_texture(GpuTextureDesc { usage, ..Default::default() })?;
        self.canvas2d.kit = Some(Kit { draw, deep, post, under, uniforms, blank, pipelines: HashMap::new() });
        Ok(())
    }

    fn canvas2d_pipeline(&mut self, key: PipeKey) -> Result<GpuRenderPipelineId, GpuError> {
        let kit = self.canvas2d.kit.as_ref().ok_or_else(|| GpuError::Unsupported("GPU canvas 2D".into()))?;
        if let Some(&id) = kit.pipelines.get(&key) { return Ok(id); }
        let (shader, entry) = match key.entry {
            Entry::Draw => (kit.draw, "fs_draw"),
            Entry::Deep => (kit.deep, "fs_draw"),
            Entry::Half => (kit.post, "fs_half"),
            Entry::Blur => (kit.post, "fs_blur"),
            Entry::Matrix => (kit.post, "fs_matrix"),
            Entry::Alpha => (kit.post, "fs_alpha"),
            Entry::Up => (kit.post, "fs_up"),
            Entry::Present => (kit.post, "fs_present"),
            Entry::Under => (kit.under, "fs_under"),
        };
        let blend = key.blend.map(|(src_factor, dst_factor)| {
            let part = GpuBlendComponent { src_factor, dst_factor, ..Default::default() };
            GpuBlendState { color: part, alpha: part }
        });
        let write_mask = if key.alpha { GpuColorWrite::ALL } else {
            GpuColorWrite::RED.union(GpuColorWrite::GREEN).union(GpuColorWrite::BLUE)
        };
        let id = self.create_render_pipeline(GpuRenderPipelineDesc {
            shader, fragment_shader: None, vertex_entry: "vs".into(), fragment_entry: Some(entry.into()),
            vertex_constants: Vec::new(), fragment_constants: Vec::new(), vertex_buffers: Vec::new(),
            topology: GpuPrimitiveTopology::TriangleList, strip_index_format: None, front_face: GpuFrontFace::Ccw,
            cull_mode: GpuCullMode::None, unclipped_depth: false, depth_stencil: None,
            color_targets: vec![Some(GpuColorTargetState { format: key.format, blend, write_mask })],
            sample_count: 1, sample_mask: u32::MAX, alpha_to_coverage: false, is_webgl: false, depth_slots: 0, label: None,
        })?;
        if let Some(kit) = &mut self.canvas2d.kit { kit.pipelines.insert(key, id); }
        Ok(id)
    }

    /// The canvas's own texture, made cleared on its first op: transparent, or opaque black
    /// for a canvas without alpha.
    fn canvas2d_backing(&mut self, target: GpuSurfaceId) -> Result<(), GpuError> {
        if self.canvas2d.backings.contains_key(&target) { return Ok(()); }
        let desc = self.surfaces.get(&target).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?.desc;
        let usage = GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_SRC).union(GpuTextureUsage::COPY_DST)
            .union(GpuTextureUsage::RENDER_ATTACHMENT);
        let texture = self.create_texture(GpuTextureDesc { width: desc.width, height: desc.height, format: desc.format, usage, ..Default::default() })?;
        let backing = Backing {
            texture, width: desc.width, height: desc.height, format: desc.format, opaque: !desc.alpha,
            premultiplied: false, blank: true,
        };
        self.canvas2d.backings.insert(target, backing);
        self.canvas2d_clear(texture, !desc.alpha).inspect_err(|_| self.canvas2d_drop(target))
    }

    fn canvas2d_clear(&mut self, texture: GpuTextureId, opaque: bool) -> Result<(), GpuError> {
        self.canvas2d.stats.passes += 1;
        self.submit(&[GpuCommand::RenderPass {
            color_attachments: vec![GpuColorAttachment {
                target: GpuRenderTarget::Texture { texture, mip_level: 0, array_layer: 0 }, view_format: None,
                resolve_target: None, store_op: GpuStoreOp::Store,
                load_op: GpuLoadOp::Clear([0., 0., 0., if opaque { 1. } else { 0. }]),
            }],
            depth_stencil_attachment: None, commands: Vec::new(), label: None,
        }])
    }

    fn canvas2d_scratch(&mut self, width: u32, height: u32, format: GpuTextureFormat) -> Result<usize, GpuError> {
        let found = self.canvas2d.scratch.iter().position(|s| !s.busy && (s.width, s.height, s.format) == (width, height, format));
        let index = match found {
            Some(index) => index,
            None => {
                let usage = GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_SRC).union(GpuTextureUsage::COPY_DST)
                    .union(GpuTextureUsage::RENDER_ATTACHMENT);
                let texture = self.create_texture(GpuTextureDesc { width, height, format, usage, ..Default::default() })?;
                self.canvas2d.scratch.push(Scratch { texture, width, height, format, busy: false, used: false });
                self.canvas2d.scratch.len() - 1
            }
        };
        let scratch = &mut self.canvas2d.scratch[index];
        (scratch.busy, scratch.used) = (true, true);
        Ok(index)
    }

    fn canvas2d_release(&mut self, index: usize) { self.canvas2d.scratch[index].busy = false; }

    /// Intermediates the batch did not need go; the ones it did stay for the next.
    fn canvas2d_trim(&mut self) {
        let (keep, drop): (Vec<_>, Vec<_>) = std::mem::take(&mut self.canvas2d.scratch).into_iter().partition(|s| s.used);
        for scratch in drop { self.destroy_texture(scratch.texture); }
        self.canvas2d.scratch = keep;
        for scratch in &mut self.canvas2d.scratch { (scratch.busy, scratch.used) = (false, false); }
        // A host frame whose backing went away no longer needs this device's view of it.
        let retired = self.frames.retirements();
        if retired != self.canvas2d.retirements_seen {
            self.canvas2d.retirements_seen = retired;
            let frames = self.frames.clone();
            let mut gone = Vec::new();
            self.canvas2d.imports.retain(|key, planes| frames.get(*key).is_some() || { gone.extend(*planes); false });
            for id in gone.into_iter().filter(|id| *id != HalId::NONE) { self.session.destroy_texture(id); }
        }
    }

    fn texture_binding(binding: u32, texture: GpuTextureId) -> GpuResourceBinding {
        GpuResourceBinding::Texture {
            sampled_format: None, group: 0, binding, texture, base_mip: 0, mip_count: 1, base_layer: 0, layer_count: 1,
            dimension: GpuTextureViewDimension::D2,
        }
    }

    fn uniform_binding(&self, slot: usize) -> Result<GpuResourceBinding, GpuError> {
        let kit = self.canvas2d.kit.as_ref().ok_or_else(|| GpuError::Unsupported("GPU canvas 2D".into()))?;
        Ok(GpuResourceBinding::UniformBuffer { group: 0, binding: 0, buffer: kit.uniforms, offset: (slot * SLOT) as u64, size: Some(SLOT as u64) })
    }

    fn draw_bindings(&self, slot: usize, source: &Source, smoothing: bool) -> Result<Vec<GpuResourceBinding>, GpuError> {
        let mut bindings = vec![
            self.uniform_binding(slot)?,
            Self::texture_binding(1, source.planes[0]),
            Self::texture_binding(2, source.planes[1]),
        ];
        if !source.deep {
            let filter = if smoothing { GpuFilterMode::Linear } else { GpuFilterMode::Nearest };
            bindings.push(GpuResourceBinding::Sampler { group: 0, binding: 3, sampler: GpuSamplerDesc {
                mag_filter: filter, min_filter: filter, ..Default::default()
            } });
        }
        Ok(bindings)
    }

    /// One pass of one draw over `scissor` of `target`.
    fn canvas2d_pass(&mut self, target: GpuRenderTarget, clear: bool, scissor: [u32; 4], pipeline: GpuRenderPipelineId,
        bindings: Vec<GpuResourceBinding>, record: &[u8]) -> Result<(), GpuError> {
        let uniforms = self.canvas2d.kit.as_ref().ok_or_else(|| GpuError::Unsupported("GPU canvas 2D".into()))?.uniforms;
        self.write_buffer(uniforms, 0, record)?;
        self.canvas2d.stats.passes += 1;
        self.canvas2d.stats.draws += 1;
        self.submit(&[GpuCommand::RenderPass {
            color_attachments: vec![GpuColorAttachment {
                target, view_format: None, resolve_target: None, store_op: GpuStoreOp::Store,
                load_op: if clear { GpuLoadOp::Clear([0.; 4]) } else { GpuLoadOp::Load },
            }],
            depth_stencil_attachment: None,
            commands: vec![
                GpuRenderPassCmd::SetPipeline(pipeline),
                GpuRenderPassCmd::SetBindings(bindings),
                GpuRenderPassCmd::SetScissorRect { x: scissor[0], y: scissor[1], width: scissor[2], height: scissor[3] },
                GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 },
            ],
            label: None,
        }])
    }

    fn texture_target(texture: GpuTextureId) -> GpuRenderTarget {
        GpuRenderTarget::Texture { texture, mip_level: 0, array_layer: 0 }
    }

    /// Runs what the batch gathered as one pass, and binds the frames it sampled to it.
    fn canvas2d_flush(&mut self, target: GpuSurfaceId, batch: &mut Batch) -> Result<(), GpuError> {
        let result = if batch.commands.is_empty() { Ok(()) } else {
            let texture = self.canvas2d.backings.get(&target).map(|b| b.texture)
                .ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
            let uniforms = self.canvas2d.kit.as_ref().ok_or_else(|| GpuError::Unsupported("GPU canvas 2D".into()))?.uniforms;
            self.canvas2d.stats.passes += 1;
            let commands = std::mem::take(&mut batch.commands);
            self.write_buffer(uniforms, 0, &std::mem::take(&mut batch.uniforms)).and_then(|()| self.submit(&[GpuCommand::RenderPass {
                color_attachments: vec![GpuColorAttachment {
                    target: Self::texture_target(texture), view_format: None, resolve_target: None,
                    store_op: GpuStoreOp::Store, load_op: GpuLoadOp::Load,
                }],
                depth_stencil_attachment: None, commands, label: None,
            }]))
        };
        self.canvas2d_settle(batch);
        result
    }

    /// After the pass that sampled them: host planes lose their stand-in ids, and their
    /// readers wait on the queue for that pass to complete.
    fn canvas2d_settle(&mut self, batch: &mut Batch) {
        for id in batch.borrowed.drain(..) { self.textures.remove(&id); }
        for read in batch.reads.drain(..) { self.session.retain_read(read); }
    }

    /// Colour times alpha from here on, for a draw that blends.
    fn canvas2d_premultiply(&mut self, target: GpuSurfaceId, batch: &mut Batch) -> Result<(), GpuError> {
        let Some(backing) = self.canvas2d.backings.get_mut(&target) else { return invalid("unknown canvas surface") };
        if backing.premultiplied { return Ok(()); }
        backing.premultiplied = true;
        // Without alpha, and with nothing drawn, both readings of the texels agree.
        if backing.opaque || backing.blank { return Ok(()); }
        let (texture, width, height, format) = (backing.texture, backing.width, backing.height, backing.format);
        self.canvas2d_flush(target, batch)?;
        let index = self.canvas2d_scratch(width, height, format)?;
        let copy = self.canvas2d.scratch[index].texture;
        let result = self.canvas2d_snapshot(texture, copy, [0, 0, width, height]).and_then(|()| {
            let blank = self.canvas2d.kit.as_ref().map(|k| k.blank).unwrap_or(copy);
            let source = Source { planes: [copy, blank], kind: 1.0, size: [width as f32, height as f32], ..blank_source(blank) };
            let rect = [0., 0., width as f32, height as f32];
            let record = draw_record(IDENTITY, rect, rect, &source, [0., 0., 0., 1.], false, false, 0.0, [0.; 4])
                .ok_or_else(|| GpuError::Validation("canvas transform".into()))?;
            let pipeline = self.canvas2d_pipeline(PipeKey {
                entry: Entry::Draw, blend: Some((GpuBlendFactor::One, GpuBlendFactor::Zero)), format, alpha: true,
            })?;
            let bindings = self.draw_bindings(0, &source, false)?;
            self.canvas2d_pass(Self::texture_target(texture), false, [0, 0, width, height], pipeline, bindings, &record)
        });
        self.canvas2d_release(index);
        result
    }

    fn canvas2d_snapshot(&mut self, from: GpuTextureId, to: GpuTextureId, [x, y, w, h]: [u32; 4]) -> Result<(), GpuError> {
        let side = |texture| GpuTextureCopyEndpoint::Texture { texture, mip_level: 0, origin: [x, y, 0], aspect: GpuTextureAspect::All };
        self.copy_texture(GpuTextureCopyOp { src: side(from), dst: side(to), extent: [w, h, 1], linear_filter: false })
    }

    /// A stand-in id for a texture of the host: bound for one pass, never owned.
    fn canvas2d_borrow(&mut self, hal: HalId, hal_format: u32, format: GpuTextureFormat, width: u32, height: u32) -> GpuTextureId {
        let desc = GpuTextureDesc { width, height, format, usage: GpuTextureUsage::TEXTURE_BINDING, ..Default::default() };
        let mut entry = TextureEntry::new(hal, hal_format, desc, 0);
        entry.mark_all_initialized();
        let id = GpuTextureId(self.alloc_id());
        self.textures.insert(id, entry);
        id
    }

    /// Pins a leased frame and makes its planes this device's to sample.
    fn canvas2d_lease(&mut self, token: makepad_web_types::SurfaceLeaseToken, batch: &mut Batch)
        -> Result<(Source, HostFrame), GpuError> {
        let (frame, read) = self.frames.pin(token)?;
        batch.reads.push(read);
        let key = HostFrameKey::from(token);
        let (kinds, formats, sizes): ([u32; 2], [(u32, GpuTextureFormat); 2], [(u32, u32); 2]) = match frame.layout {
            SurfacePlaneLayout::Rgba8 => ([texture_handle::NATIVE; 2], [(hal_fmt::RGBA8, GpuTextureFormat::Rgba8Unorm); 2],
                [(frame.width, frame.height); 2]),
            SurfacePlaneLayout::Bgra8 => ([texture_handle::NATIVE; 2], [(hal_fmt::BGRA8, GpuTextureFormat::Bgra8Unorm); 2],
                [(frame.width, frame.height); 2]),
            SurfacePlaneLayout::BiplanarNv12 => ([texture_handle::LUMA, texture_handle::CHROMA],
                [(hal_fmt::R8, GpuTextureFormat::R8Unorm), (hal_fmt::RG8, GpuTextureFormat::Rg8Unorm)],
                [(frame.width, frame.height), (frame.width.div_ceil(2), frame.height.div_ceil(2))]),
            // The HAL shows a host picture's planes as 8-bit textures only.
            SurfacePlaneLayout::BiplanarP010 => return unsupported("10-bit host surface"),
            SurfacePlaneLayout::ExternalVideo => return unsupported("external video surface"),
        };
        // A producer whose backend shares no image presents through CPU memory.
        if frame.handle == 0 { return unsupported("host surface without a shared image"); }
        let planar = frame.layout == SurfacePlaneLayout::BiplanarNv12;
        let planes = match self.canvas2d.imports.get(&key) {
            Some(planes) => *planes,
            None => {
                let planes = if planar { self.session.import_textures(frame.handle, kinds)? }
                    else { [self.session.import_texture(frame.handle, kinds[0])?, HalId::NONE] };
                self.canvas2d.imports.insert(key, planes);
                planes
            }
        };
        let blank = self.canvas2d.kit.as_ref().map(|k| k.blank).ok_or_else(|| GpuError::Unsupported("GPU canvas 2D".into()))?;
        let first = self.canvas2d_borrow(planes[0], formats[0].0, formats[0].1, sizes[0].0, sizes[0].1);
        batch.borrowed.push(first);
        let second = if planar {
            let id = self.canvas2d_borrow(planes[1], formats[1].0, formats[1].1, sizes[1].0, sizes[1].1);
            batch.borrowed.push(id);
            id
        } else { blank };
        self.canvas2d.stats.frames_sampled += 1;
        let kind = if planar { 4.0 } else if frame.opaque { 3.0 } else if frame.premultiplied { 2.0 } else { 1.0 };
        let source = Source {
            planes: [first, second], kind, size: [sizes[0].0 as f32, sizes[0].1 as f32],
            chroma: [sizes[1].0 as f32, sizes[1].1 as f32], rows: frame.color.rows(8), deep: false, flip_y: frame.flip_y, clean: true,
        };
        Ok((source, frame))
    }

    fn canvas2d_planar(&self, picture: PlanarPicture) -> Result<Source, GpuError> {
        let plane = |id: GpuTextureId| self.textures.get(&id).map(|t| (t.desc.format, t.desc.width, t.desc.height))
            .ok_or_else(|| GpuError::Validation("unknown plane texture".into()));
        let (luma, chroma) = (plane(picture.luma)?, plane(picture.chroma)?);
        let (deep, formats) = match picture.layout {
            SurfacePlaneLayout::BiplanarNv12 => (false, (GpuTextureFormat::R8Unorm, GpuTextureFormat::Rg8Unorm)),
            SurfacePlaneLayout::BiplanarP010 => (true, (GpuTextureFormat::R16Uint, GpuTextureFormat::Rg16Uint)),
            _ => return invalid("a planar picture is NV12 or P010"),
        };
        if (luma.0, chroma.0) != formats { return invalid("plane textures do not hold the picture's layout"); }
        Ok(Source {
            planes: [picture.luma, picture.chroma], kind: 4.0, size: [luma.1 as f32, luma.2 as f32],
            chroma: [chroma.1 as f32, chroma.2 as f32], rows: picture.color.rows(if deep { 10 } else { 8 }), deep, flip_y: false, clean: true,
        })
    }

    fn canvas2d_source(&mut self, target: GpuSurfaceId, source: GpuCanvas2dSource, part: [f32; 4], batch: &mut Batch)
        -> Result<(Source, Option<usize>), GpuError> {
        let blank = self.canvas2d.kit.as_ref().map(|k| k.blank).ok_or_else(|| GpuError::Unsupported("GPU canvas 2D".into()))?;
        match source {
            GpuCanvas2dSource::Lease(token) => Ok((self.canvas2d_lease(token, batch)?.0, None)),
            GpuCanvas2dSource::Texture(id) => {
                let t = self.textures.get(&id).ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
                if !matches!(t.desc.format, GpuTextureFormat::Rgba8Unorm | GpuTextureFormat::Bgra8Unorm) {
                    return unsupported("canvas image texture format");
                }
                Ok((Source { planes: [id, blank], kind: 1.0, size: [t.desc.width as f32, t.desc.height as f32], ..blank_source(blank) }, None))
            }
            GpuCanvas2dSource::Canvas(id) => {
                self.canvas2d_backing(id)?;
                let from = self.canvas2d.backings.get(&id).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
                let kind = if from.opaque { 3.0 } else if from.premultiplied { 2.0 } else { 1.0 };
                let clean = !self.canvas2d.tainted.contains(&id);
                let (texture, width, height, format) = (from.texture, from.width, from.height, from.format);
                let source = Source { planes: [texture, blank], kind, size: [width as f32, height as f32], clean, ..blank_source(blank) };
                if id != target { return Ok((source, None)); }
                // A canvas drawn onto itself reads what was there before the draw writes.
                self.canvas2d_flush(target, batch)?;
                let index = self.canvas2d_scratch(width, height, format)?;
                let copy = self.canvas2d.scratch[index].texture;
                let whole = [0, 0, width, height];
                let region = scissor_of([part[0].min(part[0] + part[2]) - 1., part[1].min(part[1] + part[3]) - 1.,
                    part[0].max(part[0] + part[2]) + 1., part[1].max(part[1] + part[3]) + 1.], whole).unwrap_or(whole);
                self.canvas2d_snapshot(texture, copy, region).inspect_err(|_| self.canvas2d_release(index))?;
                Ok((Source { planes: [copy, blank], ..source }, Some(index)))
            }
        }
    }

    fn canvas2d_clip(&self, target: GpuSurfaceId, clip: GpuCanvas2dClip) -> Result<Option<[u32; 4]>, GpuError> {
        let backing = self.canvas2d.backings.get(&target).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        let whole = [0, 0, backing.width, backing.height];
        match clip {
            GpuCanvas2dClip::None => Ok(Some(whole)),
            GpuCanvas2dClip::Rect([x, y, w, h]) => Ok(scissor_of([x as f32, y as f32, x as f32 + w as f32, y as f32 + h as f32], whole)),
            GpuCanvas2dClip::Mask(_) => unsupported("mask clip on a GPU canvas"),
        }
    }

    /// One rectangle of the op's space onto the canvas: a fill, or `source` shown in it.
    #[allow(clippy::too_many_arguments)]
    fn canvas2d_draw(&mut self, target: GpuSurfaceId, source: Option<Source>, part: [f32; 4], rect: [f32; 4], color: [f32; 4],
        smoothing: bool, draw: &GpuCanvas2dDraw, batch: &mut Batch) -> Result<(), GpuError> {
        let (src_factor, dst_factor) = blend_of(draw.composite)?;
        let Some(clip) = self.canvas2d_clip(target, draw.clip)? else { return Ok(()) };
        let (Some(rect), true) = (positive(rect), part[2] != 0.0 && part[3] != 0.0) else { return Ok(()) };
        if !draw.global_alpha.is_finite() { return Ok(()); }
        let mut filters = draw.filters.clone();
        if let Some(shadow) = draw.shadow {
            // A shadow is the picture's own, drawn under it: one more step of the chain when
            // both go onto the canvas as one.
            if draw.composite != GpuCompositeOp::SourceOver || draw.global_alpha != 1.0 {
                return unsupported("shadow under this compositing on a GPU canvas");
            }
            let [r, g, b, a] = shadow.color.map(|v| (v.clamp(0., 1.) * 255.).round() as u8);
            // `shadowBlur` is twice the deviation of the shadow's Gaussian.
            filters.push(FilterOp::DropShadow {
                offset: makepad_web_types::Point { x: shadow.offset[0], y: shadow.offset[1] }, blur: shadow.blur / 2.0,
                color: makepad_web_types::Color { r, g, b, a },
            });
        }
        self.canvas2d_premultiply(target, batch)?;
        let backing = self.canvas2d.backings.get_mut(&target).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        backing.blank = false;
        let (format, opaque, texture) = (backing.format, backing.opaque, backing.texture);
        let blank = self.canvas2d.kit.as_ref().map(|k| k.blank).ok_or_else(|| GpuError::Unsupported("GPU canvas 2D".into()))?;
        let source_or_fill = source.unwrap_or_else(|| blank_source(blank));
        let entry = if source_or_fill.deep { Entry::Deep } else { Entry::Draw };
        let color = [color[0], color[1], color[2], color[3] * if filters.is_empty() { draw.global_alpha.clamp(0., 1.) } else { 1.0 }];
        let bounds = device_bounds(draw.transform, rect);
        if filters.is_empty() {
            let area = if unbounded(draw.composite) { Some(clip) } else { scissor_of(bounds, clip) };
            let Some(area) = area else { return Ok(()) };
            let slot = batch.uniforms.len() / SLOT;
            let Some(record) = draw_record(draw.transform, rect, part, &source_or_fill, color, smoothing, source_or_fill.flip_y, 0.0, [0.; 4])
                else { return Ok(()) };
            let pipeline = self.canvas2d_pipeline(PipeKey { entry, blend: Some((src_factor, dst_factor)), format, alpha: !opaque })?;
            let bindings = self.draw_bindings(slot, &source_or_fill, smoothing)?;
            batch.uniforms.extend(record);
            batch.commands.extend([
                GpuRenderPassCmd::SetPipeline(pipeline),
                GpuRenderPassCmd::SetBindings(bindings),
                GpuRenderPassCmd::SetScissorRect { x: area[0], y: area[1], width: area[2], height: area[3] },
                GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 },
            ]);
            self.canvas2d.stats.draws += 1;
            if slot + 1 == SLOTS { self.canvas2d_flush(target, batch)?; }
            return Ok(());
        }
        // The filtered picture is made aside, as large as the draw and what the chain adds
        // around it, and then goes onto the canvas as one image.
        self.canvas2d_flush(target, batch)?;
        let margin = reach(&filters);
        let (width, height) = (clip[2] + clip[0], clip[3] + clip[1]);
        let room = [-margin, -margin, width as f32 + margin, height as f32 + margin];
        let l = (bounds[0] - margin).floor().max(room[0]);
        let t = (bounds[1] - margin).floor().max(room[1]);
        let r = (bounds[2] + margin).ceil().min(room[2]);
        let b = (bounds[3] + margin).ceil().min(room[3]);
        if r <= l || b <= t { return Ok(()); }
        let limit = self.limits.max_texture_dim_2d as f32;
        if r - l > limit || b - t > limit { return unsupported("filtered draw larger than a texture"); }
        let work = [l, t, r - l, b - t];
        let size = (work[2] as u32, work[3] as u32);
        let first = self.canvas2d_scratch(size.0, size.1, format)?;
        let mut held = vec![first];
        let result = (|| -> Result<Option<(usize, u32)>, GpuError> {
            let stage = self.canvas2d.scratch[first].texture;
            let Some(record) = draw_record(draw.transform, rect, part, &source_or_fill, color, smoothing, source_or_fill.flip_y, 0.0,
                [work[0], work[1], 0., 0.]) else { return Ok(None) };
            let pipeline = self.canvas2d_pipeline(PipeKey { entry, blend: None, format, alpha: true })?;
            let bindings = self.draw_bindings(0, &source_or_fill, smoothing)?;
            self.canvas2d_pass(Self::texture_target(stage), true, [0, 0, size.0, size.1], pipeline, bindings, &record)?;
            let (mut current, mut level) = (first, 0u32);
            for filter in &filters {
                (current, level) = self.canvas2d_filter(*filter, current, level, size, format, &mut held)?;
            }
            Ok(Some((current, level)))
        })();
        let composite = match result {
            Ok(Some((current, level))) => {
                let area = if unbounded(draw.composite) { Some(clip) } else {
                    scissor_of([work[0], work[1], work[0] + work[2], work[1] + work[3]], clip)
                };
                match area {
                    Some(area) => {
                        let scale = (1u32 << level) as f32;
                        let view = [(size.0 as f32 / scale).ceil(), (size.1 as f32 / scale).ceil(), -work[0], -work[1]];
                        let mut record = floats(&view);
                        record.resize(32 * 4, 0);
                        record.extend(floats(&[scale, draw.global_alpha.clamp(0., 1.), 0., 0.]));
                        record.resize(SLOT, 0);
                        let from = self.canvas2d.scratch[current].texture;
                        self.canvas2d_pipeline(PipeKey { entry: Entry::Up, blend: Some((src_factor, dst_factor)), format, alpha: !opaque })
                            .and_then(|pipeline| {
                                let bindings = vec![self.uniform_binding(0)?, Self::texture_binding(1, from)];
                                self.canvas2d_pass(Self::texture_target(texture), false, area, pipeline, bindings, &record)
                            })
                    }
                    None => Ok(()),
                }
            }
            Ok(None) => Ok(()),
            Err(err) => Err(err),
        };
        for index in held { self.canvas2d_release(index); }
        composite
    }

    /// A post pass from one intermediate into another, over the part `[w, h]` of it.
    fn canvas2d_post(&mut self, entry: Entry, from: usize, to: usize, area: (u32, u32), record: Vec<u8>,
        second: Option<usize>, format: GpuTextureFormat) -> Result<(), GpuError> {
        let pipeline = self.canvas2d_pipeline(PipeKey { entry, blend: None, format, alpha: true })?;
        let mut bindings = vec![self.uniform_binding(0)?, Self::texture_binding(1, self.canvas2d.scratch[from].texture)];
        if let Some(second) = second { bindings.push(Self::texture_binding(2, self.canvas2d.scratch[second].texture)); }
        let target = Self::texture_target(self.canvas2d.scratch[to].texture);
        self.canvas2d_pass(target, false, [0, 0, area.0.max(1), area.1.max(1)], pipeline, bindings, &record)
    }

    /// An intermediate other than `taken`, of the chain's size.
    fn canvas2d_spare(&mut self, taken: &[usize], size: (u32, u32), format: GpuTextureFormat, held: &mut Vec<usize>) -> Result<usize, GpuError> {
        if let Some(&index) = held.iter().find(|index| !taken.contains(index)) { return Ok(index); }
        let index = self.canvas2d_scratch(size.0, size.1, format)?;
        held.push(index);
        Ok(index)
    }

    /// A Gaussian of `sigma` full-size pixels on the picture in `current`, which is at
    /// `level` halvings. Returns where the result is and how often it is halved.
    fn canvas2d_blur(&mut self, sigma: f32, mut current: usize, level: u32, keep: Option<usize>, size: (u32, u32),
        format: GpuTextureFormat, held: &mut Vec<usize>) -> Result<(usize, u32), GpuError> {
        if sigma.is_nan() || sigma <= 0.0 { return Ok((current, level)); }
        // A picture an earlier step left halved stays so: the pass on it covers the rest.
        let levels = blur_plan(sigma).0.max(level);
        let scale = (1u32 << levels) as f32;
        let left = (sigma * sigma - 0.25 * (scale * scale - 1.0)).max(0.25).sqrt() / scale;
        let taken: Vec<usize> = std::iter::once(current).chain(keep).collect();
        let mut other = self.canvas2d_spare(&taken, size, format, held)?;
        let extent = |level: u32| (size.0.div_ceil(1 << level), size.1.div_ceil(1 << level));
        let view = |level: u32| {
            let (w, h) = extent(level);
            let mut record = floats(&[w as f32, h as f32, 0., 0.]);
            record.resize(SLOT, 0);
            record
        };
        for step in level..levels {
            self.canvas2d_post(Entry::Half, current, other, extent(step + 1), view(step), None, format)?;
            std::mem::swap(&mut current, &mut other);
        }
        for dir in [[1.0, 0.0], [0.0, 1.0]] {
            let (w, h) = extent(levels);
            let mut record = floats(&[w as f32, h as f32, 0., 0., dir[0], dir[1], left, (left * 3.0).ceil()]);
            record.resize(SLOT, 0);
            self.canvas2d_post(Entry::Blur, current, other, (w, h), record, None, format)?;
            std::mem::swap(&mut current, &mut other);
        }
        Ok((current, levels))
    }

    /// The picture at full size again, for a step that reads it texel for texel.
    fn canvas2d_full(&mut self, current: usize, level: u32, size: (u32, u32), format: GpuTextureFormat, held: &mut Vec<usize>)
        -> Result<usize, GpuError> {
        if level == 0 { return Ok(current); }
        let other = self.canvas2d_spare(&[current], size, format, held)?;
        let scale = (1u32 << level) as f32;
        let mut record = floats(&[(size.0 as f32 / scale).ceil(), (size.1 as f32 / scale).ceil(), 0., 0.]);
        record.resize(32 * 4, 0);
        record.extend(floats(&[scale, 1., 0., 0.]));
        record.resize(SLOT, 0);
        self.canvas2d_post(Entry::Up, current, other, size, record, None, format)?;
        Ok(other)
    }

    fn canvas2d_filter(&mut self, filter: FilterOp, current: usize, level: u32, size: (u32, u32), format: GpuTextureFormat,
        held: &mut Vec<usize>) -> Result<(usize, u32), GpuError> {
        match filter {
            FilterOp::Blur(sigma) => self.canvas2d_blur(sigma, current, level, None, size, format, held),
            FilterOp::ColorMatrix(m) => {
                let current = self.canvas2d_full(current, level, size, format, held)?;
                let other = self.canvas2d_spare(&[current], size, format, held)?;
                let mut record = floats(&[size.0 as f32, size.1 as f32, 0., 0., 0., 0., 0., 0.]);
                for row in 0..4 { record.extend(floats(&m[row * 5..row * 5 + 4])); }
                record.extend(floats(&[m[4], m[9], m[14], m[19]]));
                record.resize(SLOT, 0);
                self.canvas2d_post(Entry::Matrix, current, other, size, record, None, format)?;
                Ok((other, 0))
            }
            FilterOp::DropShadow { offset, blur, color } => {
                let current = self.canvas2d_full(current, level, size, format, held)?;
                let mask = self.canvas2d_spare(&[current], size, format, held)?;
                let mut record = floats(&[size.0 as f32, size.1 as f32, 0., 0.]);
                record.resize(32 * 4, 0);
                record.extend(floats(&[1., 1., offset.x.round(), offset.y.round()]));
                record.resize(SLOT, 0);
                self.canvas2d_post(Entry::Alpha, current, mask, size, record, None, format)?;
                let (shadow, halved) = self.canvas2d_blur(blur, mask, 0, Some(current), size, format, held)?;
                let out = self.canvas2d_spare(&[current, shadow], size, format, held)?;
                let scale = (1u32 << halved) as f32;
                let mut record = floats(&[size.0 as f32, size.1 as f32, 0., 0.]);
                record.resize(28 * 4, 0);
                record.extend(floats(&[f32::from(color.r) / 255., f32::from(color.g) / 255., f32::from(color.b) / 255., f32::from(color.a) / 255.]));
                record.extend(floats(&[1., 1., 0., 0.]));
                record.extend(floats(&[(size.0 as f32 / scale).ceil(), (size.1 as f32 / scale).ceil(), scale, 0.]));
                record.resize(SLOT, 0);
                self.canvas2d_post(Entry::Under, current, out, size, record, Some(shadow), format)?;
                Ok((out, 0))
            }
        }
    }

    fn canvas2d_put(&mut self, target: GpuSurfaceId, rect: [u32; 4], rgba8: &[u8], batch: &mut Batch) -> Result<(), GpuError> {
        self.canvas2d_flush(target, batch)?;
        let backing = self.canvas2d.backings.get_mut(&target).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        let [x, y, w, h] = rect;
        if x.checked_add(w).is_none_or(|r| r > backing.width) || y.checked_add(h).is_none_or(|b| b > backing.height) {
            return invalid("canvas pixels out of bounds");
        }
        if rgba8.len() as u64 != u64::from(w) * u64::from(h) * 4 { return invalid("canvas pixels do not fill their rectangle"); }
        if w == 0 || h == 0 { return Ok(()); }
        // The whole bitmap from CPU memory is kept as it comes.
        if (w, h) == (backing.width, backing.height) { backing.premultiplied = false; }
        backing.blank = false;
        let (texture, opaque, premultiplied) = (backing.texture, backing.opaque, backing.premultiplied);
        let bgra = backing.format == GpuTextureFormat::Bgra8Unorm;
        let mut texels = rgba8.to_vec();
        for p in texels.chunks_exact_mut(4) {
            let alpha = u32::from(p[3]);
            if (opaque || premultiplied) && alpha != 255 {
                for c in &mut p[..3] { *c = ((u32::from(*c) * alpha + 127) / 255) as u8; }
            }
            if opaque { p[3] = 255; }
            if bgra { p.swap(0, 2); }
        }
        self.canvas2d.stats.put_texels += u64::from(w) * u64::from(h);
        self.write_texture(GpuTextureWriteDst { texture, mip_level: 0, origin: [x, y, 0], aspect: GpuTextureAspect::All }, &texels,
            GpuTexDataLayout {
                width: w, height: h, bytes_per_row: Some(w * 4), rows_per_image: Some(h), depth_or_array_layers: 1, offset: 0,
                flip_y: false, premultiply_alpha: false,
            })
    }

    /// `clearRect`, which no state but the transform and the clip applies to. Whole pixels become
    /// zero, the same texels whichever way they are read. A pixel covered in part keeps the rest.
    fn canvas2d_erase(&mut self, target: GpuSurfaceId, rect: [f32; 4], draw: &GpuCanvas2dDraw, batch: &mut Batch) -> Result<(), GpuError> {
        let Some(rect) = positive(rect) else { return Ok(()) };
        let Some(bounds) = whole_pixels(draw.transform, rect) else {
            let cut = GpuCanvas2dDraw { transform: draw.transform, clip: draw.clip, composite: GpuCompositeOp::DestinationOut, ..Default::default() };
            return self.canvas2d_draw(target, None, rect, rect, [0., 0., 0., 1.], false, &cut, batch);
        };
        let Some(clip) = self.canvas2d_clip(target, draw.clip)? else { return Ok(()) };
        let Some(area) = scissor_of(bounds, clip) else { return Ok(()) };
        let backing = self.canvas2d.backings.get(&target).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        let (texture, format, opaque) = (backing.texture, backing.format, backing.opaque);
        if area == [0, 0, backing.width, backing.height] {
            batch.commands.clear();
            batch.uniforms.clear();
            self.canvas2d_settle(batch);
            if let Some(backing) = self.canvas2d.backings.get_mut(&target) { backing.blank = true; }
            return self.canvas2d_clear(texture, opaque);
        }
        let blank = self.canvas2d.kit.as_ref().map(|k| k.blank).ok_or_else(|| GpuError::Unsupported("GPU canvas 2D".into()))?;
        let source = blank_source(blank);
        let slot = batch.uniforms.len() / SLOT;
        let Some(record) = draw_record(draw.transform, rect, rect, &source, [0.; 4], false, false, 0.0, [0.; 4]) else { return Ok(()) };
        let pipeline = self.canvas2d_pipeline(PipeKey {
            entry: Entry::Draw, blend: Some((GpuBlendFactor::Zero, GpuBlendFactor::Zero)), format, alpha: !opaque,
        })?;
        let bindings = self.draw_bindings(slot, &source, false)?;
        batch.uniforms.extend(record);
        batch.commands.extend([
            GpuRenderPassCmd::SetPipeline(pipeline),
            GpuRenderPassCmd::SetBindings(bindings),
            GpuRenderPassCmd::SetScissorRect { x: area[0], y: area[1], width: area[2], height: area[3] },
            GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 },
        ]);
        self.canvas2d.stats.draws += 1;
        if slot + 1 == SLOTS { self.canvas2d_flush(target, batch)?; }
        Ok(())
    }

    fn canvas2d_op(&mut self, target: GpuSurfaceId, op: &GpuCanvas2dOp, batch: &mut Batch) -> Result<(), GpuError> {
        match op {
            GpuCanvas2dOp::PutPixels { rect, rgba8 } => self.canvas2d_put(target, *rect, rgba8, batch),
            GpuCanvas2dOp::FillRect { rect, color, draw } => {
                if draw.composite == GpuCompositeOp::Clear { return self.canvas2d_erase(target, *rect, draw, batch); }
                self.canvas2d_draw(target, None, *rect, *rect, *color, false, draw, batch)
            }
            GpuCanvas2dOp::DrawImage { source, source_rect, dest_rect, smoothing, origin_clean, draw } => {
                // Refused before anything is pinned or copied for it.
                blend_of(draw.composite)?;
                let (source, copy) = self.canvas2d_source(target, *source, *source_rect, batch)?;
                if !(*origin_clean && source.clean) { self.canvas2d.tainted.insert(target); }
                let result = self.canvas2d_image(target, source, *source_rect, *dest_rect, *smoothing, draw, batch);
                if let Some(index) = copy {
                    // The copy is read by the pass that draws it.
                    let flushed = self.canvas2d_flush(target, batch);
                    self.canvas2d_release(index);
                    return result.and(flushed);
                }
                result
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn canvas2d_image(&mut self, target: GpuSurfaceId, source: Source, part: [f32; 4], rect: [f32; 4], smoothing: bool,
        draw: &GpuCanvas2dDraw, batch: &mut Batch) -> Result<(), GpuError> {
        // As `drawImage` does, a negative size turns each rectangle around its own corner on
        // its own (the draw does the destination's): nothing is mirrored.
        let Some(part) = positive(part) else { return Ok(()) };
        self.canvas2d_draw(target, Some(source), part, rect, [0., 0., 0., 1.], smoothing, draw, batch)
    }

    fn canvas2d_begin(&mut self, target: GpuSurfaceId) -> Result<Batch, GpuError> {
        self.sync_lost()?;
        self.canvas2d_kit()?;
        self.canvas2d_backing(target)?;
        Ok(Batch { commands: Vec::new(), uniforms: Vec::new(), borrowed: Vec::new(), reads: Vec::new() })
    }

    fn canvas2d_end(&mut self, target: GpuSurfaceId, mut batch: Batch, result: Result<(), GpuError>) -> Result<(), GpuError> {
        let flushed = if result.is_ok() { self.canvas2d_flush(target, &mut batch) } else {
            self.canvas2d_settle(&mut batch);
            Ok(())
        };
        self.canvas2d_trim();
        result.and(flushed)
    }

    pub(crate) fn canvas2d_run(&mut self, target: GpuSurfaceId, ops: &[GpuCanvas2dOp]) -> Result<(), GpuError> {
        let mut batch = self.canvas2d_begin(target)?;
        let result = ops.iter().try_for_each(|op| self.canvas2d_op(target, op, &mut batch));
        self.canvas2d_end(target, batch, result)
    }

    fn canvas2d_nv12(&mut self, planes: [GpuTextureId; 2], width: u32, height: u32, conversion: Nv12Conversion) -> Result<Source, GpuError> {
        // All products and sums fit exactly in a float. Round and clamp the
        // decoded texels before the regular sampler interpolates between them.
        // Even nearest uses the same UNORM rounding before alpha compositing.
        let rows = conversion.rows.map(|[y, u, v]| {
            [y as f32, u as f32, v as f32, (128 - y * conversion.black - 128 * (u + v)) as f32]
        });
        let size = [width as f32, height as f32];
        let source = Source { planes, kind: 5., size, chroma: [size[0] * 0.5, size[1] * 0.5],
            rows, deep: false, flip_y: false, clean: true };
        let format = GpuTextureFormat::Rgba8Unorm;
        let index = self.canvas2d_scratch(width, height, format)?;
        let texture = self.canvas2d.scratch[index].texture;
        let rect = [0., 0., size[0], size[1]];
        let record = draw_record(IDENTITY, rect, rect, &source, [0., 0., 0., 1.], false, false, 0., [0.; 4])
            .ok_or_else(|| GpuError::Validation("video image transform".into()))?;
        let pipeline = self.canvas2d_pipeline(PipeKey { entry: Entry::Draw, blend: None, format, alpha: true })?;
        let bindings = self.draw_bindings(0, &source, false)?;
        self.canvas2d_pass(Self::texture_target(texture), true, [0, 0, width, height], pipeline, bindings, &record)?;
        let blank = self.canvas2d.kit.as_ref().map(|kit| kit.blank).unwrap_or(texture);
        Ok(Source { planes: [texture, blank], kind: 1., size, ..blank_source(blank) })
    }

    /// Draws the picture held by the local decoder. Unlike a broker slot a
    /// native picture handle alone has no generation, so each import is scoped
    /// to this read and retires with its lease on GPU completion.
    pub(crate) fn canvas2d_draw_video(&mut self, target: GpuSurfaceId, video: &GpuCanvas2dVideo<'_>) -> Result<bool, GpuError> {
        let frame = video.frame;
        let (w, h) = (frame.width, frame.height);
        if frame.orientation != Default::default() || w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 { return Ok(false); }
        let mut batch = self.canvas2d_begin(target)?;
        let mut imported = None;
        let source = (|| {
            let (planes, conversion) = match (&frame.backing, frame.layout) {
                (VideoFrameBacking::GpuHandle { handle, full_chroma: false, .. }, VideoPixelLayout::GpuBiplanarNv12) if *handle != 0 => {
                    let Some(lease) = frame.lease.as_ref() else { return Ok(None) };
                    let Some(conversion) = lease.nv12_conversion() else { return Ok(None) };
                    let ids = self.session.import_textures(*handle, [texture_handle::LUMA, texture_handle::CHROMA])?;
                    imported = Some((ids, lease.clone()));
                    let planes = [
                        self.canvas2d_borrow(ids[0], hal_fmt::R8, GpuTextureFormat::R8Unorm, w, h),
                        self.canvas2d_borrow(ids[1], hal_fmt::RG8, GpuTextureFormat::Rg8Unorm, w / 2, h / 2),
                    ];
                    batch.borrowed.extend(planes);
                    (planes, conversion)
                }
                (VideoFrameBacking::CpuBytes(bytes), VideoPixelLayout::CpuNv12) => {
                    let Some(len) = (w as usize).checked_mul(h as usize) else { return Ok(None) };
                    if len.checked_add(len / 2) != Some(bytes.len()) { return Ok(None); }
                    let (luma, chroma) = bytes.split_at(len);
                    let mut plane = |format, width, height, rows: &[u8]| {
                        let index = self.canvas2d_scratch(width, height, format)?;
                        let texture = self.canvas2d.scratch[index].texture;
                        self.write_texture(GpuTextureWriteDst { texture, mip_level: 0, origin: [0; 3], aspect: GpuTextureAspect::All },
                            rows, GpuTexDataLayout { width, height, bytes_per_row: Some(w), rows_per_image: Some(height),
                                depth_or_array_layers: 1, offset: 0, flip_y: false, premultiply_alpha: false })?;
                        Ok::<_, GpuError>(texture)
                    };
                    let planes = [plane(GpuTextureFormat::R8Unorm, w, h, luma)?, plane(GpuTextureFormat::Rg8Unorm, w / 2, h / 2, chroma)?];
                    (planes, frame.color.nv12_conversion())
                }
                _ => return Ok(None),
            };
            self.canvas2d_nv12(planes, w, h, conversion).map(Some)
        })();
        let mut drawn = false;
        let result = match source {
            Ok(Some(source)) => {
                self.canvas2d.stats.frames_sampled += 1;
                if !video.origin_clean { self.canvas2d.tainted.insert(target); }
                drawn = true;
                self.canvas2d_image(target, source, video.source_rect, video.dest_rect, video.smoothing, video.draw, &mut batch)
            }
            Ok(None) | Err(GpuError::Unsupported(_) | GpuError::OutOfMemory(_) | GpuError::QuotaExceeded(_)) => Ok(()),
            Err(error) => Err(error),
        };
        let result = self.canvas2d_end(target, batch, result);
        if let Some((ids, lease)) = imported {
            for id in ids { self.session.destroy_texture(id); }
            self.session.retain_picture(lease);
        }
        result.map(|()| drawn)
    }

    /// `drawImage` of a picture whose planes are textures of this device: a frame decoded in
    /// software goes up as its two planes and is converted as it is drawn.
    #[allow(clippy::too_many_arguments)]
    pub fn canvas2d_draw_planar(&mut self, target: GpuSurfaceId, picture: PlanarPicture, source_rect: [f32; 4],
        dest_rect: [f32; 4], smoothing: bool, origin_clean: bool, draw: &GpuCanvas2dDraw) -> Result<(), GpuError> {
        let mut batch = self.canvas2d_begin(target)?;
        let result = blend_of(draw.composite).and_then(|_| self.canvas2d_planar(picture)).and_then(|source| {
            if !origin_clean { self.canvas2d.tainted.insert(target); }
            self.canvas2d_image(target, source, source_rect, dest_rect, smoothing, draw, &mut batch)
        });
        self.canvas2d_end(target, batch, result)
    }

    /// Before a present: the canvas's pixels go into the slot of the next frame, colour times
    /// alpha or not as the surface was made (`premultiplied_alpha`), which is how its frames
    /// are published to readers. A busy ring is told before anything is drawn.
    pub(crate) fn canvas2d_resolve(&mut self, target: GpuSurfaceId) -> Result<(), GpuError> {
        let Some(backing) = self.canvas2d.backings.get(&target) else { return Ok(()) };
        let (texture, width, height, format) = (backing.texture, backing.width, backing.height, backing.format);
        let (opaque, premultiplied) = (backing.opaque, backing.premultiplied);
        let sw = self.surfaces.get_mut(&target).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        let wanted = sw.desc.premultiplied_alpha;
        sw.reserve_present(&mut self.session)?;
        // Without alpha both readings of a texel agree.
        if opaque || premultiplied == wanted {
            return self.copy_texture(GpuTextureCopyOp {
                src: GpuTextureCopyEndpoint::Texture { texture, mip_level: 0, origin: [0; 3], aspect: GpuTextureAspect::All },
                dst: GpuTextureCopyEndpoint::Canvas(target), extent: [width, height, 1], linear_filter: false,
            });
        }
        let pipeline = self.canvas2d_pipeline(PipeKey { entry: Entry::Present, blend: None, format, alpha: true })?;
        let mut record = floats(&[width as f32, height as f32, 0., 0.]);
        record.resize(32 * 4, 0);
        record.extend(floats(&[f32::from(u8::from(wanted)), 0., 0., 0.]));
        record.resize(SLOT, 0);
        let bindings = vec![self.uniform_binding(0)?, Self::texture_binding(1, texture)];
        self.canvas2d_pass(GpuRenderTarget::Canvas(target), true, [0, 0, width, height], pipeline, bindings, &record)
    }

    /// The canvas's pixels as straight-alpha RGBA8 rows; `None` for a surface no 2D op touched.
    pub(crate) fn canvas2d_readback(&mut self, target: GpuSurfaceId, rect: [u32; 4]) -> Option<Result<Vec<u8>, GpuError>> {
        let backing = self.canvas2d.backings.get(&target)?;
        let [x, y, w, h] = rect;
        if w == 0 || h == 0 || x.checked_add(w).is_none_or(|r| r > backing.width) || y.checked_add(h).is_none_or(|b| b > backing.height) {
            return Some(invalid("canvas readback rect out of bounds"));
        }
        let (texture, format, straight) = (backing.texture, backing.format, !backing.premultiplied || backing.opaque);
        let hal = self.textures.get(&texture)?.hal_id;
        self.canvas2d.stats.read_texels += u64::from(w) * u64::from(h);
        Some(self.session.readback_texture(hal, rect).and_then(|(status, mut bytes)| {
            if status == readback::NO_RASTER { return Ok(vec![0; w as usize * h as usize * 4]); }
            if status != readback::OK && status != readback::NATIVE {
                return Err(GpuError::Validation(format!("canvas readback failed (status {status})")));
            }
            for p in bytes.chunks_exact_mut(4) {
                if status == readback::NATIVE && format == GpuTextureFormat::Bgra8Unorm { p.swap(0, 2); }
                if !straight && p[3] != 255 {
                    let a = u32::from(p[3]);
                    for c in &mut p[..3] { *c = if a == 0 { 0 } else { ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8 }; }
                }
            }
            Ok(bytes)
        }))
    }

    /// `texImage2D`, `texSubImage2D` and `copyExternalImageToTexture` of a host surface: the
    /// pinned frame goes into the texture on the GPU, unpacked as the caller declared.
    pub(crate) fn canvas2d_upload(&mut self, desc: VideoTextureUploadDesc) -> Result<(), GpuError> {
        self.sync_lost()?;
        self.canvas2d_kit()?;
        let mut batch = Batch { commands: Vec::new(), uniforms: Vec::new(), borrowed: Vec::new(), reads: Vec::new() };
        let result = self.canvas2d_upload_pinned(desc, &mut batch);
        self.canvas2d_settle(&mut batch);
        self.canvas2d_trim();
        result
    }

    fn canvas2d_upload_pinned(&mut self, desc: VideoTextureUploadDesc, batch: &mut Batch) -> Result<(), GpuError> {
        let (source, frame) = self.canvas2d_lease(desc.source, batch)?;
        if frame.revision != desc.source_revision { return invalid("the lease is not of the source's revision"); }
        let [sx, sy, sw, sh] = desc.source_rect;
        if sw == 0 || sh == 0 || sx.checked_add(sw).is_none_or(|r| r > frame.width) || sy.checked_add(sh).is_none_or(|b| b > frame.height) {
            return invalid("upload source rectangle is outside the frame");
        }
        let [dw, dh] = desc.dst_size;
        let dst = self.textures.get(&desc.dst.texture).ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
        if dst.desc.format != desc.format { return invalid("upload format is not the texture's"); }
        if desc.dst.aspect != GpuTextureAspect::All || dst.desc.sample_count > 1 { return invalid("upload needs a single-sample colour texture"); }
        dst.check_region(desc.dst.mip_level, desc.dst.origin, [dw, dh, 1])?;
        if !dst.desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) { return unsupported("upload into a texture no pass can write"); }
        use GpuTextureFormat as F;
        let linear = matches!(desc.format, F::Rgba8UnormSrgb | F::Bgra8UnormSrgb);
        if !linear && !matches!(desc.format, F::R8Unorm | F::Rg8Unorm | F::Rgba8Unorm | F::Bgra8Unorm | F::Rgb10a2Unorm
            | F::R16Float | F::Rg16Float | F::Rgba16Float | F::R32Float | F::Rg32Float | F::Rgba32Float | F::Rg11b10Ufloat) {
            return unsupported("upload into this texture format");
        }
        if dw == 0 || dh == 0 { return Ok(()); }
        let channels = match desc.channels {
            GpuUploadChannels::Rgba => 0., GpuUploadChannels::Rgb => 1., GpuUploadChannels::Rg => 2., GpuUploadChannels::Red => 3.,
            GpuUploadChannels::Alpha => 4., GpuUploadChannels::Luminance => 5., GpuUploadChannels::LuminanceAlpha => 6.,
        };
        let p3 = f32::from(u8::from(desc.unpack.color == GpuUnpackColor::DisplayP3));
        let out = if desc.unpack.premultiply_alpha { 2.0 } else { 1.0 };
        let rect = [desc.dst.origin[0] as f32, desc.dst.origin[1] as f32, dw as f32, dh as f32];
        let part = [sx as f32, sy as f32, sw as f32, sh as f32];
        let color = [f32::from(u8::from(linear)), 0., 0., 1.];
        let record = draw_record(IDENTITY, rect, part, &source, color, true, source.flip_y != desc.unpack.flip_y, out, [0., 0., channels, p3])
            .ok_or_else(|| GpuError::Validation("upload transform".into()))?;
        let pipeline = self.canvas2d_pipeline(PipeKey { entry: Entry::Draw, blend: None, format: desc.format, alpha: true })?;
        let bindings = self.draw_bindings(0, &source, true)?;
        let target = GpuRenderTarget::Texture { texture: desc.dst.texture, mip_level: desc.dst.mip_level, array_layer: desc.dst.origin[2] };
        self.canvas2d_pass(target, false, [desc.dst.origin[0], desc.dst.origin[1], dw, dh], pipeline, bindings, &record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_of_a_draw() {
        assert_eq!(positive([4., 5., -2., 3.]), Some([2., 5., 2., 3.]));
        assert_eq!(positive([0., 0., 0., 3.]), None);
        assert_eq!(positive([0., 0., f32::NAN, 3.]), None);
        let scale = [2., 0., 0., 2., 10., 20.];
        assert_eq!(device_bounds(scale, [1., 1., 3., 2.]), [11.5, 21.5, 18.5, 26.5]);
        assert_eq!(scissor_of(device_bounds(scale, [1., 1., 3., 2.]), [0, 0, 16, 64]), Some([11, 21, 5, 6]));
        assert_eq!(scissor_of([20., 0., 30., 10.], [0, 0, 16, 16]), None);
        assert_eq!(whole_pixels(scale, [1., 1., 3., 2.]), Some([12., 22., 18., 26.]));
        assert_eq!(scissor_of(whole_pixels(IDENTITY, [1., 1., 2., 2.]).unwrap(), [0, 0, 4, 4]), Some([1, 1, 2, 2]), "no pixel around it");
        assert_eq!(whole_pixels(scale, [0.25, 1., 3., 2.]), None);
        assert_eq!(whole_pixels([0., 1., -1., 0., 0., 0.], [1., 1., 3., 2.]), None);
        let m = [2., 1., -1., 3., 5., 7.];
        let inv = inverse(m).unwrap();
        let (x, y) = map(m, 3., 4.);
        let back = map(inv, x, y);
        assert!((back.0 - 3.).abs() < 1e-5 && (back.1 - 4.).abs() < 1e-5);
        assert_eq!(inverse([1., 2., 2., 4., 0., 0.]), None);
    }

    #[test]
    fn porter_duff_operators_blend_and_blend_modes_are_refused() {
        use GpuCompositeOp as Op;
        assert_eq!(blend_of(Op::SourceOver).unwrap(), (GpuBlendFactor::One, GpuBlendFactor::OneMinusSrcAlpha));
        assert_eq!(blend_of(Op::DestinationOut).unwrap(), (GpuBlendFactor::Zero, GpuBlendFactor::OneMinusSrcAlpha));
        assert_eq!(blend_of(Op::Xor).unwrap(), (GpuBlendFactor::OneMinusDstAlpha, GpuBlendFactor::OneMinusSrcAlpha));
        assert!(matches!(blend_of(Op::Multiply), Err(GpuError::Unsupported(_))));
        assert!(matches!(blend_of(Op::Luminosity), Err(GpuError::Unsupported(_))));
        for op in [Op::SourceIn, Op::SourceOut, Op::DestinationIn, Op::DestinationAtop, Op::Copy, Op::Clear] { assert!(unbounded(op)); }
        for op in [Op::SourceOver, Op::SourceAtop, Op::DestinationOver, Op::DestinationOut, Op::Lighter, Op::Xor] { assert!(!unbounded(op)); }
    }

    #[test]
    fn a_blur_runs_a_dozen_taps_a_side_at_most() {
        for sigma in [0.5f32, 1., 3.9, 4., 7.9, 8., 20., 64., 128., 1000.] {
            let (levels, left) = blur_plan(sigma);
            assert!((left * 3.0).ceil() <= 12.0, "sigma {sigma}: {levels} halvings leave {left}");
            assert!(left >= 0.5 || sigma < 0.6, "sigma {sigma}: {left}");
            // What the passes add together is the blur that was asked for.
            let scale = (1u32 << levels) as f32;
            let total = (left * scale).powi(2) + 0.25 * (scale * scale - 1.0);
            assert!((total.sqrt() - sigma).abs() < 0.01 * sigma + 0.01 || sigma < 0.6, "sigma {sigma}: {}", total.sqrt());
        }
        assert_eq!(blur_plan(3.0).0, 0);
        assert_eq!(blur_plan(40.0).0, 4);
        let chain = [FilterOp::Blur(2.), FilterOp::ColorMatrix([0.; 20]),
            FilterOp::DropShadow { offset: makepad_web_types::Point { x: -4., y: 1. }, blur: 1., color: makepad_web_types::Color { r: 0, g: 0, b: 0, a: 255 } }];
        assert_eq!(reach(&chain), 6. + 0. + 3. + 4.);
    }

    #[test]
    fn a_draw_record_is_one_uniform_slot() {
        let source = Source { planes: [GpuTextureId(1); 2], kind: 4.0, size: [8., 4.], chroma: [4., 2.],
            rows: YuvColor::default().rows(8), deep: false, flip_y: false, clean: true };
        let record = draw_record([2., 0., 0., 2., 0., 0.], [0., 0., 4., 2.], [0., 0., 8., 4.], &source, [0., 0., 0., 0.5], true, false, 0.0, [0.; 4]).unwrap();
        assert_eq!(record.len(), SLOT);
        let at = |i: usize| f32::from_le_bytes(record[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!([at(0), at(3), at(6), at(7)], [0.5, 0.5, 2., 2.], "the inverse, and the device size of a unit");
        assert_eq!([at(16), at(17), at(18), at(19)], [8., 4., 4., 2.]);
        assert_eq!(at(23), 0.5);
        assert_eq!([at(36), at(37)], [4., 1.], "two planes, smoothed");
        assert!(draw_record([0.; 6], [0.; 4], [0.; 4], &source, [0.; 4], false, false, 0.0, [0.; 4]).is_none());
    }
}
