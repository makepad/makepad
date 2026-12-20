#![forbid(unsafe_code)]

//! Binary wire codec between a host and an out-of-process GPU service. A frame is
//! `magic, version, kind, count, entries`: a batch of requests or of responses. Every count
//! and length is held to [`WireLimits`] and to the bytes left before anything is allocated
//! for it, unknown tags and trailing bytes are refused, and floats decode finite. A host
//! surface crosses only as opaque host-issued identity (an [`ExternalSurfaceId`] and a
//! [`SurfaceLeaseToken`]): no native GPU handle has an encoding.

use std::sync::Arc;

use makepad_web_types::{
    CanvasHandle, CanvasSurfaceDesc, Color, ExternalSurfaceId, FilterOp, GpuBufferDesc, GpuBufferId, GpuBufferUsage,
    GpuCanvas2dClip, GpuCanvas2dDraw, GpuCanvas2dOp, GpuCanvas2dShadow, GpuCanvas2dSource, GpuCanvasBacking,
    GpuCanvasSurface, GpuCompositeOp, GpuError, GpuSurfaceId, GpuTextureAspect, GpuTextureFormat, GpuTextureId,
    GpuTextureWriteDst, GpuUnpack, GpuUnpackColor, GpuUploadChannels, Point, SurfaceId, SurfaceLeaseToken,
    SurfaceSlotId, VideoHandle, VideoTextureUploadDesc, Web3dApi,
};

const WIRE_MAGIC: [u8; 4] = *b"MP3D";
/// Bumped on every change of the encoding.
pub const WIRE_VERSION: u16 = 2;
const REQUESTS: u8 = 1;
const RESPONSES: u8 = 2;

#[derive(Clone, Debug, PartialEq)]
pub enum GpuWireRequest {
    CreateDevice { origin: String, api: Web3dApi },
    DestroyOrigin { origin: String },
    CreateBuffer { desc: GpuBufferDesc },
    WriteBuffer { id: GpuBufferId, offset: u64, data: Vec<u8> },
    ReadBuffer { id: GpuBufferId, offset: u64, len: u64 },
    CopyBuffer { src: GpuBufferId, src_off: u64, dst: GpuBufferId, dst_off: u64, len: u64 },
    ClearBuffer { id: GpuBufferId, offset: u64, len: u64 },
    CreateCanvasSurface { desc: CanvasSurfaceDesc },
    ResizeCanvasSurface { id: GpuSurfaceId, width: u32, height: u32 },
    DestroyCanvasSurface { id: GpuSurfaceId },
    /// Presents the canvas `id` as the host surface `surface`, which the host issued.
    PresentCanvas { id: GpuSurfaceId, surface: ExternalSurfaceId },
    /// RGBA8 rows of `[x, y, width, height]` of a canvas.
    ReadbackCanvas { id: GpuSurfaceId, rect: [u32; 4] },
    /// Runs `ops` in order on the 2D canvas `target`.
    Canvas2d { target: GpuSurfaceId, ops: Vec<GpuCanvas2dOp> },
    UploadVideoTexture { desc: VideoTextureUploadDesc },
    SignalFence { fence_id: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuWireResponse {
    Ok,
    BufferId(GpuBufferId),
    SurfaceId(GpuSurfaceId),
    Bytes(Vec<u8>),
    Presented(GpuPresentedFrame),
    Error(GpuError),
}

/// A presented canvas frame as it crosses: the host surface it stands for, its revision and
/// the lease of the frame. A frame without GPU sharing carries its RGBA8 pixels as well.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuPresentedFrame {
    pub surface: ExternalSurfaceId,
    pub resource_gen: u64,
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    pub flip_y: bool,
    pub lease: Option<SurfaceLeaseToken>,
    /// Exactly `width * height * 4` bytes.
    pub pixels: Option<Arc<Vec<u8>>>,
}

impl GpuPresentedFrame {
    /// What of a presented frame may cross a process boundary. A native backing keeps only
    /// its lease, so a frame with neither a lease nor CPU pixels is refused.
    pub fn new(surface: ExternalSurfaceId, resource_gen: u64, frame: &GpuCanvasSurface) -> Result<Self, GpuError> {
        let (flip_y, pixels) = match &frame.backing {
            GpuCanvasBacking::SharedNative { flip_y, .. } => (*flip_y, None),
            GpuCanvasBacking::CpuRgba8 { pixels, flip_y } => (*flip_y, Some(pixels.clone())),
        };
        let presented = Self {
            surface, resource_gen, frame_id: frame.frame_id, width: frame.width, height: frame.height, flip_y,
            lease: frame.lease_token(), pixels,
        };
        presented.check()?;
        Ok(presented)
    }

    fn check(&self) -> Result<(), GpuError> {
        if let Some(lease) = &self.lease { check_lease(lease)?; }
        match &self.pixels {
            Some(pixels) => check_rgba(self.width, self.height, pixels.len()),
            None if self.lease.is_some() => Ok(()),
            None => Err(refused("a shared frame crosses only under its lease")),
        }
    }
}

/// What one frame may hold. Encoding refuses what decoding would, so a frame one side writes
/// the other reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireLimits {
    /// Requests or responses in one frame.
    pub max_entries: usize,
    /// The whole frame.
    pub max_frame_bytes: usize,
    /// One origin, label or error message.
    pub max_string_bytes: usize,
    /// One byte payload: buffer data, canvas pixels, a readback.
    pub max_blob_bytes: usize,
    /// Ops of one canvas request.
    pub max_canvas_ops: usize,
    /// Filters of one draw state.
    pub max_filters: usize,
}

impl WireLimits {
    /// A sender splits more work over several frames.
    pub const DEFAULT: Self = Self {
        max_entries: 1 << 16, max_frame_bytes: 64 << 20, max_string_bytes: 4 << 10, max_blob_bytes: 64 << 20,
        max_canvas_ops: 1 << 20, max_filters: 256,
    };

    pub fn encode_requests(&self, requests: &[GpuWireRequest]) -> Result<Vec<u8>, GpuError> { encode(requests, self) }
    pub fn decode_requests(&self, bytes: &[u8]) -> Result<Vec<GpuWireRequest>, GpuError> { decode(bytes, self) }
    pub fn encode_responses(&self, responses: &[GpuWireResponse]) -> Result<Vec<u8>, GpuError> { encode(responses, self) }
    pub fn decode_responses(&self, bytes: &[u8]) -> Result<Vec<GpuWireResponse>, GpuError> { decode(bytes, self) }
}

pub fn encode_batch(requests: &[GpuWireRequest]) -> Result<Vec<u8>, GpuError> { WireLimits::DEFAULT.encode_requests(requests) }
pub fn decode_batch(bytes: &[u8]) -> Result<Vec<GpuWireRequest>, GpuError> { WireLimits::DEFAULT.decode_requests(bytes) }
pub fn encode_response_batch(responses: &[GpuWireResponse]) -> Result<Vec<u8>, GpuError> { WireLimits::DEFAULT.encode_responses(responses) }
pub fn decode_response_batch(bytes: &[u8]) -> Result<Vec<GpuWireResponse>, GpuError> { WireLimits::DEFAULT.decode_responses(bytes) }
pub fn encode_request(request: &GpuWireRequest) -> Result<Vec<u8>, GpuError> { encode_batch(std::slice::from_ref(request)) }
pub fn decode_request(bytes: &[u8]) -> Result<GpuWireRequest, GpuError> { one(decode_batch(bytes)?) }
pub fn encode_response(response: &GpuWireResponse) -> Result<Vec<u8>, GpuError> { encode_response_batch(std::slice::from_ref(response)) }
pub fn decode_response(bytes: &[u8]) -> Result<GpuWireResponse, GpuError> { one(decode_response_batch(bytes)?) }

fn one<T>(entries: Vec<T>) -> Result<T, GpuError> {
    let [entry] = <[T; 1]>::try_from(entries).map_err(|_| refused("expected one entry"))?;
    Ok(entry)
}

fn refused(why: &str) -> GpuError { GpuError::Validation(format!("GPU wire: {why}")) }

trait Entry: Sized {
    const KIND: u8;
    fn put(&self, w: &mut Writer<'_>) -> Result<(), GpuError>;
    fn get(r: &mut Reader<'_>) -> Result<Self, GpuError>;
}

fn encode<T: Entry>(entries: &[T], limits: &WireLimits) -> Result<Vec<u8>, GpuError> {
    let mut w = Writer { out: Vec::with_capacity(64), limits };
    w.out.extend_from_slice(&WIRE_MAGIC);
    w.u16(WIRE_VERSION);
    w.u8(T::KIND);
    w.len(entries.len(), limits.max_entries)?;
    for entry in entries {
        entry.put(&mut w)?;
        if w.out.len() > limits.max_frame_bytes { return Err(refused("frame over its limit")); }
    }
    Ok(w.out)
}

fn decode<T: Entry>(bytes: &[u8], limits: &WireLimits) -> Result<Vec<T>, GpuError> {
    if bytes.len() > limits.max_frame_bytes { return Err(refused("frame over its limit")); }
    let mut r = Reader { buf: bytes, limits };
    if r.array::<4>()? != WIRE_MAGIC { return Err(refused("bad magic")); }
    let version = r.u16()?;
    if version != WIRE_VERSION { return Err(refused(&format!("unsupported version {version}"))); }
    if r.u8()? != T::KIND { return Err(refused("frame of another kind")); }
    let count = r.count(limits.max_entries, 1)?;
    // Entries grow with what decodes, never with what a count claims.
    let mut entries = Vec::new();
    for _ in 0..count { entries.push(T::get(&mut r)?); }
    if !r.buf.is_empty() { return Err(refused("trailing bytes")); }
    Ok(entries)
}

struct Writer<'a> {
    out: Vec<u8>,
    limits: &'a WireLimits,
}

impl Writer<'_> {
    fn u8(&mut self, v: u8) { self.out.push(v); }
    fn bool(&mut self, v: bool) { self.u8(u8::from(v)); }
    fn u16(&mut self, v: u16) { self.out.extend_from_slice(&v.to_le_bytes()); }
    fn u32(&mut self, v: u32) { self.out.extend_from_slice(&v.to_le_bytes()); }
    fn u64(&mut self, v: u64) { self.out.extend_from_slice(&v.to_le_bytes()); }
    fn u32s(&mut self, v: &[u32]) { for &x in v { self.u32(x); } }

    fn f32s(&mut self, v: &[f32]) -> Result<(), GpuError> {
        for &x in v {
            if !x.is_finite() { return Err(refused("non-finite float")); }
            self.out.extend_from_slice(&x.to_le_bytes());
        }
        Ok(())
    }

    fn len(&mut self, n: usize, max: usize) -> Result<(), GpuError> {
        let n = u32::try_from(n).ok().filter(|_| n <= max).ok_or_else(|| refused("length over its limit"))?;
        self.u32(n);
        Ok(())
    }

    fn blob(&mut self, bytes: &[u8]) -> Result<(), GpuError> {
        self.len(bytes.len(), self.limits.max_blob_bytes)?;
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    fn string(&mut self, s: &str) -> Result<(), GpuError> {
        self.len(s.len(), self.limits.max_string_bytes)?;
        self.out.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    limits: &'a WireLimits,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], GpuError> {
        let (head, rest) = self.buf.split_at_checked(n).ok_or_else(|| refused("frame truncated"))?;
        self.buf = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], GpuError> {
        <[u8; N]>::try_from(self.take(N)?).map_err(|_| refused("frame truncated"))
    }

    fn u8(&mut self) -> Result<u8, GpuError> { Ok(self.array::<1>()?[0]) }
    fn u16(&mut self) -> Result<u16, GpuError> { self.array().map(u16::from_le_bytes) }
    fn u32(&mut self) -> Result<u32, GpuError> { self.array().map(u32::from_le_bytes) }
    fn u64(&mut self) -> Result<u64, GpuError> { self.array().map(u64::from_le_bytes) }

    fn bool(&mut self) -> Result<bool, GpuError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(refused("bad bool")),
        }
    }

    fn u32s<const N: usize>(&mut self) -> Result<[u32; N], GpuError> {
        let mut out = [0; N];
        for x in &mut out { *x = self.u32()?; }
        Ok(out)
    }

    fn f32s<const N: usize>(&mut self) -> Result<[f32; N], GpuError> {
        let mut out = [0.0; N];
        for x in &mut out {
            *x = f32::from_le_bytes(self.array()?);
            if !x.is_finite() { return Err(refused("non-finite float")); }
        }
        Ok(out)
    }

    fn f32(&mut self) -> Result<f32, GpuError> { Ok(self.f32s::<1>()?[0]) }

    /// A length of at most `max` bytes that the frame still holds.
    fn len(&mut self, max: usize) -> Result<usize, GpuError> {
        let n = usize::try_from(self.u32()?).map_err(|_| refused("length over its limit"))?;
        if n > max || n > self.buf.len() { return Err(refused("length over its limit or past the frame")); }
        Ok(n)
    }

    /// A count of at most `max` items of at least `item_bytes` each that the frame still holds.
    fn count(&mut self, max: usize, item_bytes: usize) -> Result<usize, GpuError> {
        let n = usize::try_from(self.u32()?).map_err(|_| refused("count over its limit"))?;
        if n > max || n.checked_mul(item_bytes).is_none_or(|bytes| bytes > self.buf.len()) {
            return Err(refused("count over its limit or past the frame"));
        }
        Ok(n)
    }

    fn blob(&mut self) -> Result<&'a [u8], GpuError> {
        let n = self.len(self.limits.max_blob_bytes)?;
        self.take(n)
    }

    fn string(&mut self) -> Result<String, GpuError> {
        let n = self.len(self.limits.max_string_bytes)?;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| refused("invalid UTF-8"))
    }

    fn tag<T: Copy>(&mut self, table: &[T]) -> Result<T, GpuError> {
        table.get(usize::from(self.u8()?)).copied().ok_or_else(|| refused("unknown tag"))
    }
}

// Fieldless enums encode as their declaration index; each table lists every variant in order.
const APIS: [Web3dApi; 3] = [Web3dApi::WebGl1, Web3dApi::WebGl2, Web3dApi::WebGpu];
const ASPECTS: [GpuTextureAspect; 3] = [GpuTextureAspect::All, GpuTextureAspect::StencilOnly, GpuTextureAspect::DepthOnly];
const CHANNELS: [GpuUploadChannels; 7] = {
    use GpuUploadChannels::*;
    [Rgba, Rgb, Rg, Red, Alpha, Luminance, LuminanceAlpha]
};
const UNPACK_COLORS: [GpuUnpackColor; 3] = [GpuUnpackColor::None, GpuUnpackColor::Srgb, GpuUnpackColor::DisplayP3];
const COMPOSITES: [GpuCompositeOp; 27] = {
    use GpuCompositeOp::*;
    [SourceOver, SourceIn, SourceOut, SourceAtop, DestinationOver, DestinationIn, DestinationOut, DestinationAtop,
        Lighter, Copy, Xor, Multiply, Screen, Overlay, Darken, Lighten, ColorDodge, ColorBurn, HardLight, SoftLight,
        Difference, Exclusion, Hue, Saturation, Color, Luminosity, Clear]
};
const FORMATS: [GpuTextureFormat; 52] = {
    use GpuTextureFormat::*;
    [R8Unorm, R8Snorm, R8Uint, R8Sint, R16Uint, R16Sint, R16Float, Rg8Unorm, Rg8Snorm, Rg8Uint, Rg8Sint,
        R32Uint, R32Sint, R32Float, Rg16Uint, Rg16Sint, Rg16Float,
        Rgba8Unorm, Rgba8UnormSrgb, Rgba8Snorm, Rgba8Uint, Rgba8Sint, Bgra8Unorm, Bgra8UnormSrgb,
        Rgb10a2Unorm, Rgb10a2Uint, Rg11b10Ufloat, Rgb9e5Ufloat, Rg32Uint, Rg32Sint, Rg32Float,
        Rgba16Uint, Rgba16Sint, Rgba16Float, Rgba32Uint, Rgba32Sint, Rgba32Float,
        Depth16Unorm, Depth24Plus, Depth24PlusStencil8, Depth32Float, Depth32FloatStencil8, Stencil8,
        Bc1RgbaUnorm, Bc1RgbaUnormSrgb, Bc3RgbaUnorm, Bc3RgbaUnormSrgb, Bc5RgUnorm, Bc7RgbaUnorm, Bc7RgbaUnormSrgb,
        Astc4x4Unorm, Astc4x4UnormSrgb]
};

fn rgba_len(width: u32, height: u32) -> Option<u64> { (u64::from(width) * u64::from(height)).checked_mul(4) }

fn check_rgba(width: u32, height: u32, len: usize) -> Result<(), GpuError> {
    if rgba_len(width, height) == Some(len as u64) { Ok(()) } else { Err(refused("pixels do not match their size")) }
}

// What a reply must carry has to fit one payload.
fn check_reply(len: Option<u64>, limits: &WireLimits) -> Result<(), GpuError> {
    if len.is_some_and(|len| len <= limits.max_blob_bytes as u64) { Ok(()) } else { Err(refused("reply over its limit")) }
}

// A host issues no lease with a zero field.
fn check_lease(lease: &SurfaceLeaseToken) -> Result<(), GpuError> {
    let ids = [lease.context_id, lease.process_incarnation, lease.slot.surface_id.0, lease.slot.surface_incarnation,
        lease.frame_seq, lease.backing_alloc];
    if ids.contains(&0) { Err(refused("invalid lease identity")) } else { Ok(()) }
}

fn unit(v: f32) -> bool { (0.0..=1.0).contains(&v) }

// A device given a negative radius or a colour or alpha past 0..=1 would misbehave.
fn check_draw(draw: &GpuCanvas2dDraw) -> Result<(), GpuError> {
    let radii_ok = draw.filters.iter().all(|filter| match filter {
        FilterOp::Blur(radius) | FilterOp::DropShadow { blur: radius, .. } => *radius >= 0.0,
        FilterOp::ColorMatrix(_) => true,
    });
    let shadow_ok = draw.shadow.as_ref().is_none_or(|s| s.blur >= 0.0 && s.color.iter().all(|&c| unit(c)));
    if unit(draw.global_alpha) && radii_ok && shadow_ok { Ok(()) } else { Err(refused("draw state out of range")) }
}

fn put_lease(w: &mut Writer<'_>, lease: &SurfaceLeaseToken) -> Result<(), GpuError> {
    check_lease(lease)?;
    w.u64(lease.context_id);
    w.u64(lease.process_incarnation);
    w.u64(lease.slot.surface_id.0);
    w.u64(lease.slot.surface_incarnation);
    w.u16(lease.slot.slot_index);
    w.u64(lease.frame_seq);
    w.u64(lease.backing_alloc);
    Ok(())
}

fn get_lease(r: &mut Reader<'_>) -> Result<SurfaceLeaseToken, GpuError> {
    let (context_id, process_incarnation) = (r.u64()?, r.u64()?);
    let slot = SurfaceSlotId { surface_id: GpuSurfaceId(r.u64()?), surface_incarnation: r.u64()?, slot_index: r.u16()? };
    let lease = SurfaceLeaseToken { context_id, process_incarnation, slot, frame_seq: r.u64()?, backing_alloc: r.u64()? };
    check_lease(&lease)?;
    Ok(lease)
}

fn put_surface(w: &mut Writer<'_>, surface: ExternalSurfaceId) {
    let (tag, id) = match surface {
        ExternalSurfaceId::Video(VideoHandle(id)) => (0, id),
        ExternalSurfaceId::Canvas(CanvasHandle(id)) => (1, id),
        ExternalSurfaceId::Embedded(SurfaceId(id)) => (2, id),
    };
    w.u8(tag);
    w.u64(id);
}

fn get_surface(r: &mut Reader<'_>) -> Result<ExternalSurfaceId, GpuError> {
    let tag = r.u8()?;
    let id = r.u64()?;
    match tag {
        0 => Ok(ExternalSurfaceId::Video(VideoHandle(id))),
        1 => Ok(ExternalSurfaceId::Canvas(CanvasHandle(id))),
        2 => Ok(ExternalSurfaceId::Embedded(SurfaceId(id))),
        _ => Err(refused("unknown surface tag")),
    }
}

fn put_draw(w: &mut Writer<'_>, draw: &GpuCanvas2dDraw) -> Result<(), GpuError> {
    check_draw(draw)?;
    let limits = w.limits;
    w.f32s(&draw.transform)?;
    match draw.clip {
        GpuCanvas2dClip::None => w.u8(0),
        GpuCanvas2dClip::Rect(rect) => { w.u8(1); w.u32s(&rect); }
        GpuCanvas2dClip::Mask(texture) => { w.u8(2); w.u64(texture.0); }
    }
    w.f32s(&[draw.global_alpha])?;
    w.u8(draw.composite as u8);
    w.len(draw.filters.len(), limits.max_filters)?;
    for filter in &draw.filters {
        match filter {
            FilterOp::Blur(radius) => { w.u8(0); w.f32s(&[*radius])?; }
            FilterOp::ColorMatrix(matrix) => { w.u8(1); w.f32s(matrix)?; }
            FilterOp::DropShadow { offset, blur, color } => {
                w.u8(2);
                w.f32s(&[offset.x, offset.y, *blur])?;
                w.out.extend_from_slice(&[color.r, color.g, color.b, color.a]);
            }
        }
    }
    match &draw.shadow {
        None => w.u8(0),
        Some(shadow) => { w.u8(1); w.f32s(&shadow.offset)?; w.f32s(&[shadow.blur])?; w.f32s(&shadow.color)?; }
    }
    Ok(())
}

fn get_draw(r: &mut Reader<'_>) -> Result<GpuCanvas2dDraw, GpuError> {
    let transform = r.f32s()?;
    let clip = match r.u8()? {
        0 => GpuCanvas2dClip::None,
        1 => GpuCanvas2dClip::Rect(r.u32s()?),
        2 => GpuCanvas2dClip::Mask(GpuTextureId(r.u64()?)),
        _ => return Err(refused("unknown clip tag")),
    };
    let global_alpha = r.f32()?;
    let composite = r.tag(&COMPOSITES)?;
    let count = r.count(r.limits.max_filters, 5)?;
    let mut filters = Vec::new();
    for _ in 0..count {
        filters.push(match r.u8()? {
            0 => FilterOp::Blur(r.f32()?),
            1 => FilterOp::ColorMatrix(r.f32s()?),
            2 => {
                let [x, y, blur] = r.f32s::<3>()?;
                let [cr, cg, cb, ca] = r.array::<4>()?;
                FilterOp::DropShadow { offset: Point { x, y }, blur, color: Color { r: cr, g: cg, b: cb, a: ca } }
            }
            _ => return Err(refused("unknown filter tag")),
        });
    }
    let shadow = match r.u8()? {
        0 => None,
        1 => Some(GpuCanvas2dShadow { offset: r.f32s()?, blur: r.f32()?, color: r.f32s()? }),
        _ => return Err(refused("unknown shadow tag")),
    };
    let draw = GpuCanvas2dDraw { transform, clip, global_alpha, composite, filters, shadow };
    check_draw(&draw)?;
    Ok(draw)
}

fn put_op(w: &mut Writer<'_>, op: &GpuCanvas2dOp) -> Result<(), GpuError> {
    match op {
        GpuCanvas2dOp::PutPixels { rect, rgba8 } => {
            check_rgba(rect[2], rect[3], rgba8.len())?;
            w.u8(0);
            w.u32s(rect);
            w.blob(rgba8)?;
        }
        GpuCanvas2dOp::FillRect { rect, color, draw } => {
            if !color.iter().all(|&c| unit(c)) { return Err(refused("colour out of range")); }
            w.u8(1);
            w.f32s(rect)?;
            w.f32s(color)?;
            put_draw(w, draw)?;
        }
        GpuCanvas2dOp::DrawImage { source, source_rect, dest_rect, smoothing, origin_clean, draw } => {
            w.u8(2);
            match source {
                GpuCanvas2dSource::Lease(lease) => { w.u8(0); put_lease(w, lease)?; }
                GpuCanvas2dSource::Canvas(id) => { w.u8(1); w.u64(id.0); }
                GpuCanvas2dSource::Texture(id) => { w.u8(2); w.u64(id.0); }
            }
            w.f32s(source_rect)?;
            w.f32s(dest_rect)?;
            w.bool(*smoothing);
            w.bool(*origin_clean);
            put_draw(w, draw)?;
        }
    }
    Ok(())
}

// The smallest op: `PutPixels` of no pixels.
const MIN_OP_BYTES: usize = 21;

fn get_op(r: &mut Reader<'_>) -> Result<GpuCanvas2dOp, GpuError> {
    match r.u8()? {
        0 => {
            let rect = r.u32s::<4>()?;
            let rgba8 = r.blob()?;
            check_rgba(rect[2], rect[3], rgba8.len())?;
            Ok(GpuCanvas2dOp::PutPixels { rect, rgba8: Arc::new(rgba8.to_vec()) })
        }
        1 => {
            let (rect, color) = (r.f32s()?, r.f32s::<4>()?);
            if !color.iter().all(|&c| unit(c)) { return Err(refused("colour out of range")); }
            Ok(GpuCanvas2dOp::FillRect { rect, color, draw: get_draw(r)? })
        }
        2 => {
            let source = match r.u8()? {
                0 => GpuCanvas2dSource::Lease(get_lease(r)?),
                1 => GpuCanvas2dSource::Canvas(GpuSurfaceId(r.u64()?)),
                2 => GpuCanvas2dSource::Texture(GpuTextureId(r.u64()?)),
                _ => return Err(refused("unknown source tag")),
            };
            Ok(GpuCanvas2dOp::DrawImage {
                source, source_rect: r.f32s()?, dest_rect: r.f32s()?, smoothing: r.bool()?, origin_clean: r.bool()?,
                draw: get_draw(r)?,
            })
        }
        _ => Err(refused("unknown canvas op tag")),
    }
}

fn put_upload(w: &mut Writer<'_>, desc: &VideoTextureUploadDesc) -> Result<(), GpuError> {
    put_lease(w, &desc.source)?;
    w.u64(desc.source_revision);
    w.u32s(&desc.source_rect);
    w.bool(desc.origin_clean);
    w.u64(desc.dst.texture.0);
    w.u32(desc.dst.mip_level);
    w.u32s(&desc.dst.origin);
    w.u8(desc.dst.aspect as u8);
    w.u32s(&desc.dst_size);
    w.u8(desc.format as u8);
    w.u8(desc.channels as u8);
    w.bool(desc.unpack.flip_y);
    w.bool(desc.unpack.premultiply_alpha);
    w.u8(desc.unpack.color as u8);
    Ok(())
}

fn get_upload(r: &mut Reader<'_>) -> Result<VideoTextureUploadDesc, GpuError> {
    let (source, source_revision, source_rect, origin_clean) = (get_lease(r)?, r.u64()?, r.u32s()?, r.bool()?);
    let dst = GpuTextureWriteDst { texture: GpuTextureId(r.u64()?), mip_level: r.u32()?, origin: r.u32s()?, aspect: r.tag(&ASPECTS)? };
    Ok(VideoTextureUploadDesc {
        source, source_revision, source_rect, origin_clean, dst, dst_size: r.u32s()?, format: r.tag(&FORMATS)?,
        channels: r.tag(&CHANNELS)?,
        unpack: GpuUnpack { flip_y: r.bool()?, premultiply_alpha: r.bool()?, color: r.tag(&UNPACK_COLORS)? },
    })
}

const CANVAS_FLAGS: u8 = 0x3f;

fn put_canvas(w: &mut Writer<'_>, desc: &CanvasSurfaceDesc) {
    w.u32(desc.width);
    w.u32(desc.height);
    w.u8(desc.format as u8);
    w.u8(u8::from(desc.alpha) | u8::from(desc.depth) << 1 | u8::from(desc.stencil) << 2 | u8::from(desc.antialias) << 3
        | u8::from(desc.premultiplied_alpha) << 4 | u8::from(desc.preserve_drawing_buffer) << 5);
}

fn get_canvas(r: &mut Reader<'_>) -> Result<CanvasSurfaceDesc, GpuError> {
    let (width, height, format, flags) = (r.u32()?, r.u32()?, r.tag(&FORMATS)?, r.u8()?);
    if flags & !CANVAS_FLAGS != 0 { return Err(refused("unknown canvas flags")); }
    Ok(CanvasSurfaceDesc {
        width, height, format, alpha: flags & 1 != 0, depth: flags & 2 != 0, stencil: flags & 4 != 0,
        antialias: flags & 8 != 0, premultiplied_alpha: flags & 16 != 0, preserve_drawing_buffer: flags & 32 != 0,
    })
}

impl Entry for GpuWireRequest {
    const KIND: u8 = REQUESTS;

    fn put(&self, w: &mut Writer<'_>) -> Result<(), GpuError> {
        let limits = w.limits;
        match self {
            Self::CreateDevice { origin, api } => { w.u8(1); w.string(origin)?; w.u8(*api as u8); }
            Self::DestroyOrigin { origin } => { w.u8(2); w.string(origin)?; }
            Self::CreateBuffer { desc } => {
                w.u8(3);
                w.u64(desc.size);
                w.u32(desc.usage.0);
                match &desc.label {
                    Some(label) => { w.u8(1); w.string(label)?; }
                    None => w.u8(0),
                }
            }
            Self::WriteBuffer { id, offset, data } => { w.u8(4); w.u64(id.0); w.u64(*offset); w.blob(data)?; }
            Self::ReadBuffer { id, offset, len } => {
                check_reply(Some(*len), limits)?;
                w.u8(5);
                w.u64(id.0);
                w.u64(*offset);
                w.u64(*len);
            }
            Self::CopyBuffer { src, src_off, dst, dst_off, len } => {
                w.u8(6);
                for v in [src.0, *src_off, dst.0, *dst_off, *len] { w.u64(v); }
            }
            Self::ClearBuffer { id, offset, len } => { w.u8(7); w.u64(id.0); w.u64(*offset); w.u64(*len); }
            Self::CreateCanvasSurface { desc } => { w.u8(8); put_canvas(w, desc); }
            Self::ResizeCanvasSurface { id, width, height } => { w.u8(9); w.u64(id.0); w.u32(*width); w.u32(*height); }
            Self::DestroyCanvasSurface { id } => { w.u8(10); w.u64(id.0); }
            Self::PresentCanvas { id, surface } => { w.u8(11); w.u64(id.0); put_surface(w, *surface); }
            Self::ReadbackCanvas { id, rect } => {
                check_reply(rgba_len(rect[2], rect[3]), limits)?;
                w.u8(12);
                w.u64(id.0);
                w.u32s(rect);
            }
            Self::Canvas2d { target, ops } => {
                w.u8(13);
                w.u64(target.0);
                w.len(ops.len(), limits.max_canvas_ops)?;
                for op in ops {
                    put_op(w, op)?;
                    if w.out.len() > limits.max_frame_bytes { return Err(refused("frame over its limit")); }
                }
            }
            Self::UploadVideoTexture { desc } => { w.u8(14); put_upload(w, desc)?; }
            Self::SignalFence { fence_id } => { w.u8(15); w.u64(*fence_id); }
        }
        Ok(())
    }

    fn get(r: &mut Reader<'_>) -> Result<Self, GpuError> {
        Ok(match r.u8()? {
            1 => Self::CreateDevice { origin: r.string()?, api: r.tag(&APIS)? },
            2 => Self::DestroyOrigin { origin: r.string()? },
            3 => {
                let (size, usage) = (r.u64()?, GpuBufferUsage(r.u32()?));
                let label = match r.u8()? {
                    0 => None,
                    1 => Some(r.string()?),
                    _ => return Err(refused("bad label tag")),
                };
                Self::CreateBuffer { desc: GpuBufferDesc { size, usage, label } }
            }
            4 => Self::WriteBuffer { id: GpuBufferId(r.u64()?), offset: r.u64()?, data: r.blob()?.to_vec() },
            5 => {
                let (id, offset, len) = (GpuBufferId(r.u64()?), r.u64()?, r.u64()?);
                check_reply(Some(len), r.limits)?;
                Self::ReadBuffer { id, offset, len }
            }
            6 => Self::CopyBuffer {
                src: GpuBufferId(r.u64()?), src_off: r.u64()?, dst: GpuBufferId(r.u64()?), dst_off: r.u64()?, len: r.u64()?,
            },
            7 => Self::ClearBuffer { id: GpuBufferId(r.u64()?), offset: r.u64()?, len: r.u64()? },
            8 => Self::CreateCanvasSurface { desc: get_canvas(r)? },
            9 => Self::ResizeCanvasSurface { id: GpuSurfaceId(r.u64()?), width: r.u32()?, height: r.u32()? },
            10 => Self::DestroyCanvasSurface { id: GpuSurfaceId(r.u64()?) },
            11 => Self::PresentCanvas { id: GpuSurfaceId(r.u64()?), surface: get_surface(r)? },
            12 => {
                let (id, rect) = (GpuSurfaceId(r.u64()?), r.u32s::<4>()?);
                check_reply(rgba_len(rect[2], rect[3]), r.limits)?;
                Self::ReadbackCanvas { id, rect }
            }
            13 => {
                let target = GpuSurfaceId(r.u64()?);
                let count = r.count(r.limits.max_canvas_ops, MIN_OP_BYTES)?;
                let mut ops = Vec::new();
                for _ in 0..count { ops.push(get_op(r)?); }
                Self::Canvas2d { target, ops }
            }
            14 => Self::UploadVideoTexture { desc: get_upload(r)? },
            15 => Self::SignalFence { fence_id: r.u64()? },
            _ => return Err(refused("unknown request tag")),
        })
    }
}

const ERRORS: [fn(String) -> GpuError; 6] = [
    GpuError::ContextLost, GpuError::OutOfMemory, GpuError::QuotaExceeded, GpuError::Validation,
    GpuError::ShaderCompile, GpuError::Unsupported,
];

impl Entry for GpuWireResponse {
    const KIND: u8 = RESPONSES;

    fn put(&self, w: &mut Writer<'_>) -> Result<(), GpuError> {
        match self {
            Self::Ok => w.u8(0),
            Self::BufferId(id) => { w.u8(1); w.u64(id.0); }
            Self::SurfaceId(id) => { w.u8(2); w.u64(id.0); }
            Self::Bytes(bytes) => { w.u8(3); w.blob(bytes)?; }
            Self::Presented(frame) => {
                frame.check()?;
                w.u8(4);
                put_surface(w, frame.surface);
                w.u64(frame.resource_gen);
                w.u64(frame.frame_id);
                w.u32(frame.width);
                w.u32(frame.height);
                w.bool(frame.flip_y);
                match &frame.lease {
                    Some(lease) => { w.u8(1); put_lease(w, lease)?; }
                    None => w.u8(0),
                }
                match &frame.pixels {
                    Some(pixels) => { w.u8(1); w.blob(pixels)?; }
                    None => w.u8(0),
                }
            }
            Self::Error(err) => {
                let (kind, message) = match err {
                    GpuError::ContextLost(m) => (0, m),
                    GpuError::OutOfMemory(m) => (1, m),
                    GpuError::QuotaExceeded(m) => (2, m),
                    GpuError::Validation(m) => (3, m),
                    GpuError::ShaderCompile(m) => (4, m),
                    GpuError::Unsupported(m) => (5, m),
                };
                // A failure always crosses; a long message is cut at a character boundary.
                let mut end = message.len().min(w.limits.max_string_bytes);
                while !message.is_char_boundary(end) { end -= 1; }
                w.u8(5);
                w.u8(kind);
                w.string(&message[..end])?;
            }
        }
        Ok(())
    }

    fn get(r: &mut Reader<'_>) -> Result<Self, GpuError> {
        Ok(match r.u8()? {
            0 => Self::Ok,
            1 => Self::BufferId(GpuBufferId(r.u64()?)),
            2 => Self::SurfaceId(GpuSurfaceId(r.u64()?)),
            3 => Self::Bytes(r.blob()?.to_vec()),
            4 => {
                let (surface, resource_gen, frame_id) = (get_surface(r)?, r.u64()?, r.u64()?);
                let (width, height, flip_y) = (r.u32()?, r.u32()?, r.bool()?);
                let lease = match r.u8()? {
                    0 => None,
                    1 => Some(get_lease(r)?),
                    _ => return Err(refused("bad lease tag")),
                };
                let pixels = match r.u8()? {
                    0 => None,
                    1 => Some(Arc::new(r.blob()?.to_vec())),
                    _ => return Err(refused("bad pixels tag")),
                };
                let frame = GpuPresentedFrame { surface, resource_gen, frame_id, width, height, flip_y, lease, pixels };
                frame.check()?;
                Self::Presented(frame)
            }
            5 => {
                let error = r.tag(&ERRORS)?;
                Self::Error(error(r.string()?))
            }
            _ => return Err(refused("unknown response tag")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(n: u64) -> SurfaceLeaseToken {
        SurfaceLeaseToken {
            context_id: 3, process_incarnation: 4,
            slot: SurfaceSlotId { surface_id: GpuSurfaceId(5), surface_incarnation: 2, slot_index: 1 }, frame_seq: n, backing_alloc: 77,
        }
    }

    fn draw() -> GpuCanvas2dDraw {
        GpuCanvas2dDraw {
            transform: [2., 0., 0., 2., 10., -4.5], clip: GpuCanvas2dClip::Rect([1, 2, 30, 40]), global_alpha: 0.5,
            composite: GpuCompositeOp::Luminosity,
            filters: vec![FilterOp::Blur(3.), FilterOp::ColorMatrix([0.25; 20]),
                FilterOp::DropShadow { offset: Point { x: 1., y: -2. }, blur: 4., color: Color { r: 1, g: 2, b: 3, a: 4 } }],
            shadow: Some(GpuCanvas2dShadow { offset: [3., 4.], blur: 2., color: [0., 0.5, 1., 1.] }),
        }
    }

    fn ops() -> Vec<GpuCanvas2dOp> {
        let image = |source| GpuCanvas2dOp::DrawImage {
            source, source_rect: [0., 0., 64., 32.], dest_rect: [1., 1., 32., 16.], smoothing: false, origin_clean: true,
            draw: draw(),
        };
        vec![
            GpuCanvas2dOp::PutPixels { rect: [0, 0, 2, 1], rgba8: Arc::new(vec![9; 8]) },
            GpuCanvas2dOp::FillRect { rect: [0., 0., 8., -4.], color: [1., 0., 0., 1.], draw: GpuCanvas2dDraw::default() },
            GpuCanvas2dOp::FillRect {
                rect: [1., 1., 2., 2.], color: [0.; 4],
                draw: GpuCanvas2dDraw { clip: GpuCanvas2dClip::Mask(GpuTextureId(6)), composite: GpuCompositeOp::Clear, ..draw() },
            },
            image(GpuCanvas2dSource::Lease(lease(9))),
            image(GpuCanvas2dSource::Canvas(GpuSurfaceId(2))),
            image(GpuCanvas2dSource::Texture(GpuTextureId(8))),
        ]
    }

    fn requests() -> Vec<GpuWireRequest> {
        use GpuWireRequest::*;
        let upload = VideoTextureUploadDesc {
            source: lease(9), source_revision: 9, source_rect: [0, 0, 640, 360], origin_clean: false,
            dst: GpuTextureWriteDst { texture: GpuTextureId(4), mip_level: 1, origin: [2, 0, 3], aspect: GpuTextureAspect::DepthOnly },
            dst_size: [2, 4], format: GpuTextureFormat::Astc4x4UnormSrgb, channels: GpuUploadChannels::LuminanceAlpha,
            unpack: GpuUnpack { flip_y: true, premultiply_alpha: true, color: GpuUnpackColor::DisplayP3 },
        };
        vec![
            CreateDevice { origin: "https://a.test".into(), api: Web3dApi::WebGpu },
            DestroyOrigin { origin: "https://a.test".into() },
            CreateBuffer { desc: GpuBufferDesc { size: 4096, usage: GpuBufferUsage(0x28), label: Some("verts".into()) } },
            CreateBuffer { desc: GpuBufferDesc { size: 16, usage: GpuBufferUsage(4), label: None } },
            WriteBuffer { id: GpuBufferId(3), offset: 16, data: vec![1, 2, 3, 4] },
            ReadBuffer { id: GpuBufferId(3), offset: 0, len: 64 },
            CopyBuffer { src: GpuBufferId(3), src_off: 0, dst: GpuBufferId(4), dst_off: 16, len: 32 },
            ClearBuffer { id: GpuBufferId(4), offset: 0, len: 32 },
            CreateCanvasSurface { desc: CanvasSurfaceDesc { format: GpuTextureFormat::Rgba16Float, stencil: true, ..CanvasSurfaceDesc::default() } },
            ResizeCanvasSurface { id: GpuSurfaceId(9), width: 640, height: 480 },
            DestroyCanvasSurface { id: GpuSurfaceId(9) },
            PresentCanvas { id: GpuSurfaceId(9), surface: ExternalSurfaceId::Canvas(CanvasHandle(41)) },
            PresentCanvas { id: GpuSurfaceId(9), surface: ExternalSurfaceId::Video(VideoHandle(42)) },
            PresentCanvas { id: GpuSurfaceId(9), surface: ExternalSurfaceId::Embedded(SurfaceId(43)) },
            ReadbackCanvas { id: GpuSurfaceId(9), rect: [1, 2, 3, 4] },
            Canvas2d { target: GpuSurfaceId(2), ops: ops() },
            UploadVideoTexture { desc: upload },
            SignalFence { fence_id: 77 },
        ]
    }

    fn frame(n: u64, pixels: bool, leased: bool) -> GpuPresentedFrame {
        GpuPresentedFrame {
            surface: ExternalSurfaceId::Canvas(CanvasHandle(41)), resource_gen: n, frame_id: n + 100, width: 2, height: 1,
            flip_y: n % 2 == 0, lease: leased.then(|| lease(n)), pixels: pixels.then(|| Arc::new(vec![255, 0, 0, 255, 0, 255, 0, 255])),
        }
    }

    fn responses() -> Vec<GpuWireResponse> {
        use GpuWireResponse::*;
        let mut all = vec![Ok, BufferId(GpuBufferId(42)), SurfaceId(GpuSurfaceId(7)), Bytes(vec![9, 8, 7]),
            Presented(frame(1, false, true)), Presented(frame(2, true, true)), Presented(frame(3, true, false))];
        all.extend(ERRORS.map(|error| Error(error("lost: ä".into()))));
        all
    }

    #[test]
    fn every_request_and_response_round_trips_alone_and_in_one_batch() {
        for request in requests() {
            let bytes = encode_request(&request).unwrap();
            assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), WIRE_VERSION);
            assert_eq!(decode_request(&bytes).unwrap(), request);
            assert!(decode_response(&bytes).is_err(), "a request frame never reads as responses");
        }
        for response in responses() {
            assert_eq!(decode_response(&encode_response(&response).unwrap()).unwrap(), response);
        }
        assert_eq!(decode_batch(&encode_batch(&requests()).unwrap()).unwrap(), requests());
        assert_eq!(decode_response_batch(&encode_response_batch(&responses()).unwrap()).unwrap(), responses());
        assert!(decode_request(&encode_batch(&requests()).unwrap()).is_err(), "one request is one entry");
        assert!(decode_batch(&encode_batch(&[]).unwrap()).unwrap().is_empty());

        // Every variant of every table has its own tag, in declaration order.
        for (i, format) in FORMATS.iter().enumerate() { assert_eq!(*format as usize, i); }
        for (i, op) in COMPOSITES.iter().enumerate() { assert_eq!(*op as usize, i); }
        for (i, channels) in CHANNELS.iter().enumerate() { assert_eq!(*channels as usize, i); }
        for (i, color) in UNPACK_COLORS.iter().enumerate() { assert_eq!(*color as usize, i); }
        for (i, aspect) in ASPECTS.iter().enumerate() { assert_eq!(*aspect as usize, i); }
        for (i, api) in APIS.iter().enumerate() { assert_eq!(*api as usize, i); }
        let long = GpuWireResponse::Error(GpuError::Validation(format!("a{}", "ä".repeat(3000))));
        let GpuWireResponse::Error(GpuError::Validation(cut)) = decode_response(&encode_response(&long).unwrap()).unwrap() else { panic!() };
        assert_eq!(cut.len(), 4095, "a long message is cut at the limit, on a character boundary");
    }

    #[test]
    fn truncated_frames_unknown_tags_and_trailing_bytes_are_refused_at_every_offset() {
        let requests = encode_batch(&requests()).unwrap();
        let responses = encode_response_batch(&responses()).unwrap();
        for n in 0..requests.len() { assert!(decode_batch(&requests[..n]).is_err(), "request frame cut at {n}"); }
        for n in 0..responses.len() { assert!(decode_response_batch(&responses[..n]).is_err(), "response frame cut at {n}"); }
        assert!(decode_batch(&[requests.as_slice(), &[0]].concat()).is_err());
        assert!(decode_response_batch(&[responses.as_slice(), &[0]].concat()).is_err());
        let patched = |bytes: &[u8], at: usize, value: u8| { let mut b = bytes.to_vec(); b[at] = value; b };
        // The first entry's tag follows the 11-byte header.
        assert!(decode_batch(&patched(&requests, 11, 0xee)).is_err());
        assert!(decode_batch(&patched(&requests, 11, 0)).is_err());
        assert!(decode_response_batch(&patched(&responses, 11, 0xee)).is_err());
        assert!(decode_batch(&patched(&requests, 0, b'X')).is_err(), "magic");
        assert!(decode_batch(&patched(&requests, 4, 1)).is_err(), "version 1 frames are not read");
        let device = encode_request(&GpuWireRequest::CreateDevice { origin: "x".into(), api: Web3dApi::WebGl1 }).unwrap();
        assert!(decode_request(&patched(&device, device.len() - 1, 3)).is_err(), "unknown API");
        let canvas = encode_request(&GpuWireRequest::CreateCanvasSurface { desc: CanvasSurfaceDesc::default() }).unwrap();
        assert!(decode_request(&patched(&canvas, canvas.len() - 1, 0x40)).is_err(), "unknown canvas flag");
        assert!(decode_request(&patched(&canvas, canvas.len() - 2, 52)).is_err(), "unknown texture format");
        let errors = encode_response(&GpuWireResponse::Error(GpuError::Unsupported(String::new()))).unwrap();
        assert!(decode_response(&patched(&errors, 12, 6)).is_err(), "unknown error kind");
    }

    #[test]
    fn oversized_counts_and_lengths_are_refused_before_allocating() {
        let header = |kind: u8, count: u32| [WIRE_MAGIC.as_slice(), &WIRE_VERSION.to_le_bytes(), &[kind], &count.to_le_bytes()].concat();
        assert!(decode_batch(&header(REQUESTS, u32::MAX)).is_err());
        assert!(decode_batch(&[header(REQUESTS, 2), vec![15; 9]].concat()).is_err(), "a count past the entries");
        // CreateDevice whose origin claims 4 GiB, WriteBuffer whose data claims 1 GiB, ops and filters claiming billions.
        assert!(decode_batch(&[header(REQUESTS, 1), vec![1], u32::MAX.to_le_bytes().to_vec(), vec![b'a'; 64]].concat()).is_err());
        assert!(decode_batch(&[header(REQUESTS, 1), vec![4], vec![0; 16], (1u32 << 30).to_le_bytes().to_vec(), vec![0; 10]].concat()).is_err());
        assert!(decode_batch(&[header(REQUESTS, 1), vec![13], vec![0; 8], u32::MAX.to_le_bytes().to_vec(), vec![0; 64]].concat()).is_err());
        let fill = GpuWireRequest::Canvas2d { target: GpuSurfaceId(1), ops: vec![GpuCanvas2dOp::FillRect {
            rect: [0.; 4], color: [0.; 4], draw: GpuCanvas2dDraw::default() }] };
        let mut bytes = encode_request(&fill).unwrap();
        let filters = bytes.len() - 5;
        bytes[filters..filters + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_request(&bytes).is_err());

        // Each limit holds on both sides.
        let tight = WireLimits { max_entries: 2, max_frame_bytes: 512, max_string_bytes: 8, max_blob_bytes: 16, max_canvas_ops: 1, max_filters: 1 };
        let fence = GpuWireRequest::SignalFence { fence_id: 1 };
        let refuse = |requests: &[GpuWireRequest]| {
            let bytes = WireLimits::DEFAULT.encode_requests(requests).unwrap();
            assert!(tight.encode_requests(requests).is_err(), "{requests:?}");
            assert!(tight.decode_requests(&bytes).is_err(), "{requests:?}");
        };
        tight.decode_requests(&tight.encode_requests(&[fence.clone(), fence.clone()]).unwrap()).unwrap();
        refuse(&[fence.clone(), fence.clone(), fence]);
        refuse(&[GpuWireRequest::DestroyOrigin { origin: "https://long.test".into() }]);
        refuse(&[GpuWireRequest::WriteBuffer { id: GpuBufferId(1), offset: 0, data: vec![0; 17] }]);
        refuse(&[GpuWireRequest::ReadBuffer { id: GpuBufferId(1), offset: 0, len: 17 }]);
        refuse(&[GpuWireRequest::ReadbackCanvas { id: GpuSurfaceId(1), rect: [0, 0, 3, 2] }]);
        refuse(&[GpuWireRequest::Canvas2d { target: GpuSurfaceId(1), ops: ops()[..2].to_vec() }]);
        refuse(&[GpuWireRequest::Canvas2d { target: GpuSurfaceId(1), ops: ops()[3..4].to_vec() }]);
        refuse(&[GpuWireRequest::Canvas2d { target: GpuSurfaceId(1), ops: vec![GpuCanvas2dOp::FillRect {
            rect: [0.; 4], color: [0.; 4], draw: GpuCanvas2dDraw { filters: vec![FilterOp::ColorMatrix([1.; 20]); 6], ..Default::default() } }] }]);
        let image = GpuWireRequest::Canvas2d { target: GpuSurfaceId(1), ops: vec![GpuCanvas2dOp::DrawImage {
            source: GpuCanvas2dSource::Lease(lease(1)), source_rect: [0.; 4], dest_rect: [0.; 4], smoothing: true, origin_clean: true,
            draw: GpuCanvas2dDraw { filters: vec![FilterOp::ColorMatrix([1.; 20])], ..draw() } }] };
        tight.decode_requests(&tight.encode_requests(std::slice::from_ref(&image)).unwrap()).unwrap();
        refuse(&[image.clone(), image]);
        let huge = GpuWireRequest::ReadbackCanvas { id: GpuSurfaceId(1), rect: [0, 0, u32::MAX, u32::MAX] };
        assert!(encode_request(&huge).is_err(), "a readback no reply can carry");
        let mut bytes = encode_request(&GpuWireRequest::ReadbackCanvas { id: GpuSurfaceId(1), rect: [0; 4] }).unwrap();
        let at = bytes.len() - 8;
        bytes[at..].copy_from_slice(&[0xff; 8]);
        assert!(decode_request(&bytes).is_err());
        let mismatched = GpuWireRequest::Canvas2d { target: GpuSurfaceId(1), ops: vec![GpuCanvas2dOp::PutPixels { rect: [0, 0, 2, 2], rgba8: Arc::new(vec![0; 15]) }] };
        assert!(encode_request(&mismatched).is_err(), "pixels that do not fill their rectangle");
        let mut overflow = encode_request(&GpuWireRequest::Canvas2d { target: GpuSurfaceId(1), ops: ops()[..1].to_vec() }).unwrap();
        let rect = 11 + 1 + 8 + 4 + 1;
        overflow[rect + 8..rect + 16].copy_from_slice(&[0xff; 8]);
        assert!(decode_request(&overflow).is_err(), "a size whose pixel count overflows");
        assert!(tight.decode_responses(&encode_response(&GpuWireResponse::Bytes(vec![0; 17])).unwrap()).is_err());
    }

    #[test]
    fn floats_decode_finite_and_in_range_or_are_refused() {
        let fill = |rect: [f32; 4], color: [f32; 4], draw: GpuCanvas2dDraw|
            GpuWireRequest::Canvas2d { target: GpuSurfaceId(1), ops: vec![GpuCanvas2dOp::FillRect { rect, color, draw }] };
        let ok = GpuCanvas2dDraw::default();
        for bad in [
            fill([f32::NAN, 0., 1., 1.], [0.; 4], ok.clone()),
            fill([0., f32::INFINITY, 1., 1.], [0.; 4], ok.clone()),
            fill([0.; 4], [1.5, 0., 0., 1.], ok.clone()),
            fill([0.; 4], [0.; 4], GpuCanvas2dDraw { transform: [1., 0., 0., f32::NEG_INFINITY, 0., 0.], ..ok.clone() }),
            fill([0.; 4], [0.; 4], GpuCanvas2dDraw { global_alpha: 1.01, ..ok.clone() }),
            fill([0.; 4], [0.; 4], GpuCanvas2dDraw { filters: vec![FilterOp::Blur(-1.)], ..ok.clone() }),
            fill([0.; 4], [0.; 4], GpuCanvas2dDraw { filters: vec![FilterOp::ColorMatrix([f32::NAN; 20])], ..ok.clone() }),
            fill([0.; 4], [0.; 4], GpuCanvas2dDraw { shadow: Some(GpuCanvas2dShadow { offset: [0.; 2], blur: -0.5, color: [0.; 4] }), ..ok.clone() }),
            fill([0.; 4], [0.; 4], GpuCanvas2dDraw { shadow: Some(GpuCanvas2dShadow { offset: [0.; 2], blur: 1., color: [0., 2., 0., 0.] }), ..ok.clone() }),
        ] {
            assert!(encode_request(&bad).is_err(), "{bad:?}");
        }

        // A sender that skips the checks gets the same refusals: patch a valid frame's sentinels.
        let sentinel = 1234.5f32;
        let valid = encode_request(&fill([sentinel, 0., 1., 1.], [0.; 4], GpuCanvas2dDraw { global_alpha: 0.75, ..ok.clone() })).unwrap();
        let patch = |from: f32, to: f32| {
            let at = valid.windows(4).position(|w| w == from.to_le_bytes()).unwrap();
            let mut bytes = valid.clone();
            bytes[at..at + 4].copy_from_slice(&to.to_le_bytes());
            bytes
        };
        decode_request(&valid).unwrap();
        for bad in [f32::NAN, f32::INFINITY, -f32::INFINITY] {
            assert!(decode_request(&patch(sentinel, bad)).is_err(), "{bad}");
        }
        assert!(decode_request(&patch(0.75, 1.5)).is_err(), "alpha past one");
        assert!(decode_request(&patch(0.75, -0.25)).is_err(), "alpha below zero");
        let blur = encode_request(&fill([0.; 4], [0.; 4], GpuCanvas2dDraw { filters: vec![FilterOp::Blur(sentinel)], ..ok })).unwrap();
        let at = blur.windows(4).position(|w| w == sentinel.to_le_bytes()).unwrap();
        let mut negative = blur.clone();
        negative[at..at + 4].copy_from_slice(&(-sentinel).to_le_bytes());
        assert!(decode_request(&negative).is_err(), "a negative blur radius");
    }

    #[test]
    fn no_encoding_path_emits_a_native_handle() {
        const HANDLE: u64 = 0x5EC2_E7FA_CE0F_F1CE;
        let native = |leased: bool| GpuCanvasSurface {
            frame_id: 7, width: 64, height: 32, backing: GpuCanvasBacking::SharedNative { handle: HANDLE, flip_y: true },
            lease: leased.then(|| makepad_web_types::GpuSurfaceLease::from_token(lease(7))),
        };
        let surface = ExternalSurfaceId::Canvas(CanvasHandle(41));
        let presented = GpuPresentedFrame::new(surface, 3, &native(true)).unwrap();
        assert_eq!(presented, GpuPresentedFrame {
            surface, resource_gen: 3, frame_id: 7, width: 64, height: 32, flip_y: true, lease: Some(lease(7)), pixels: None,
        });
        assert!(GpuPresentedFrame::new(surface, 3, &native(false)).is_err(), "a native frame without a lease has no identity to cross with");
        let cpu = |len| GpuCanvasSurface {
            frame_id: 8, width: 2, height: 1, backing: GpuCanvasBacking::CpuRgba8 { pixels: Arc::new(vec![1; len]), flip_y: false }, lease: None,
        };
        assert_eq!(GpuPresentedFrame::new(surface, 4, &cpu(8)).unwrap().pixels.unwrap().len(), 8);
        assert!(GpuPresentedFrame::new(surface, 4, &cpu(9)).is_err(), "CPU pixels are bounded by their size");

        let frames = [GpuWireResponse::Presented(presented.clone()), GpuWireResponse::Presented(GpuPresentedFrame::new(surface, 4, &cpu(8)).unwrap())];
        let mut encodings = vec![encode_response_batch(&frames).unwrap(), encode_response_batch(&responses()).unwrap(),
            encode_batch(&requests()).unwrap()];
        encodings.extend(frames.iter().map(|frame| encode_response(frame).unwrap()));
        for bytes in &encodings {
            for pattern in [HANDLE.to_le_bytes(), HANDLE.to_be_bytes()] {
                assert!(!bytes.windows(8).any(|w| w == pattern), "native handle on the wire");
            }
        }
        let tampered = GpuPresentedFrame { lease: None, ..presented };
        assert!(encode_response(&GpuWireResponse::Presented(tampered)).is_err(), "neither lease nor pixels");
        let zero = GpuPresentedFrame { lease: Some(SurfaceLeaseToken { backing_alloc: 0, ..lease(7) }), ..frame(1, false, true) };
        assert!(encode_response(&GpuWireResponse::Presented(zero)).is_err(), "a lease the host never issued");
    }
}
