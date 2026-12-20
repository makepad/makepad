//! Textures and buffers of the Metal backend: HAL formats to Metal formats, storage creation
//! (render targets, depth, sampled vec textures, mip chains, cube faces, IOSurface-backed shared
//! textures), buffers with copy-on-write against the GPU. Moved from os/apple/metal.rs
//! (`update_render_target`, `update_depth_stencil`, `update_vec_texture`, `update_shared_texture`,
//! `update_from_shared_handle`, `MetalBuffer`).

use crate::session::TextureObj;
use crate::types::*;
use makepad_apple_sys::*;

/// Raw `MTLPixelFormat` value (u64) supporting formats beyond `makepad_apple_sys::MTLPixelFormat`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct MtlFmt(pub u64);

impl MtlFmt {
    pub const INVALID: Self = Self(0);
    pub const R8_UNORM: Self = Self(10);
    pub const R8_SNORM: Self = Self(12);
    pub const R8_UINT: Self = Self(13);
    pub const R8_SINT: Self = Self(14);
    pub const R16_UINT: Self = Self(23);
    pub const R16_SINT: Self = Self(24);
    pub const R16_FLOAT: Self = Self(25);
    pub const RG8_UNORM: Self = Self(30);
    pub const RG8_SNORM: Self = Self(32);
    pub const RG8_UINT: Self = Self(33);
    pub const RG8_SINT: Self = Self(34);
    pub const R32_UINT: Self = Self(53);
    pub const R32_SINT: Self = Self(54);
    pub const R32_FLOAT: Self = Self(55);
    pub const RG16_UINT: Self = Self(63);
    pub const RG16_SINT: Self = Self(64);
    pub const RG16_FLOAT: Self = Self(65);
    pub const RGBA8_UNORM: Self = Self(70);
    pub const RGBA8_UNORM_SRGB: Self = Self(71);
    pub const RGBA8_SNORM: Self = Self(72);
    pub const RGBA8_UINT: Self = Self(73);
    pub const RGBA8_SINT: Self = Self(74);
    pub const BGRA8_UNORM: Self = Self(80);
    pub const BGRA8_UNORM_SRGB: Self = Self(81);
    pub const RGB10A2_UNORM: Self = Self(90);
    pub const RGB10A2_UINT: Self = Self(91);
    pub const RG11B10_FLOAT: Self = Self(92);
    pub const RGB9E5_FLOAT: Self = Self(93);
    pub const RG32_UINT: Self = Self(103);
    pub const RG32_SINT: Self = Self(104);
    pub const RG32_FLOAT: Self = Self(105);
    pub const RGBA16_UINT: Self = Self(113);
    pub const RGBA16_SINT: Self = Self(114);
    pub const RGBA16_FLOAT: Self = Self(115);
    pub const RGBA32_UINT: Self = Self(123);
    pub const RGBA32_SINT: Self = Self(124);
    pub const RGBA32_FLOAT: Self = Self(125);
    pub const BC5_RG_UNORM: Self = Self(142);
    pub const BC7_RGBA_UNORM: Self = Self(152);
    pub const ASTC_4X4_LDR: Self = Self(204);
    pub const DEPTH16_UNORM: Self = Self(250);
    pub const DEPTH32_FLOAT: Self = Self(252);
    pub const DEPTH32_FLOAT_STENCIL8: Self = Self(260);

    pub const fn has_stencil(self) -> bool {
        self.0 == Self::DEPTH32_FLOAT_STENCIL8.0
    }
}

impl std::fmt::Debug for MtlFmt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match *self {
            Self::INVALID => "Invalid",
            Self::R8_UNORM => "R8Unorm",
            Self::R8_SNORM => "R8Snorm",
            Self::R8_UINT => "R8Uint",
            Self::R8_SINT => "R8Sint",
            Self::R16_UINT => "R16Uint",
            Self::R16_SINT => "R16Sint",
            Self::RG8_SNORM => "RG8Snorm",
            Self::RG8_UINT => "RG8Uint",
            Self::RG8_SINT => "RG8Sint",
            Self::RG16_UINT => "RG16Uint",
            Self::RG16_SINT => "RG16Sint",
            Self::RGBA8_UINT => "RGBA8Uint",
            Self::RGBA8_SINT => "RGBA8Sint",
            Self::RGB10A2_UINT => "RGB10A2Uint",
            Self::RGB9E5_FLOAT => "RGB9E5Float",
            Self::RG32_UINT => "RG32Uint",
            Self::RG32_SINT => "RG32Sint",
            Self::RGBA16_UINT => "RGBA16Uint",
            Self::RGBA16_SINT => "RGBA16Sint",
            Self::R16_FLOAT => "R16Float",
            Self::RG8_UNORM => "RG8Unorm",
            Self::R32_UINT => "R32Uint",
            Self::R32_SINT => "R32Sint",
            Self::R32_FLOAT => "R32Float",
            Self::RG16_FLOAT => "RG16Float",
            Self::RGBA8_UNORM => "RGBA8Unorm",
            Self::RGBA8_UNORM_SRGB => "RGBA8Unorm_sRGB",
            Self::RGBA8_SNORM => "RGBA8Snorm",
            Self::BGRA8_UNORM => "BGRA8Unorm",
            Self::BGRA8_UNORM_SRGB => "BGRA8Unorm_sRGB",
            Self::RGB10A2_UNORM => "RGB10A2Unorm",
            Self::RG11B10_FLOAT => "RG11B10Float",
            Self::RG32_FLOAT => "RG32Float",
            Self::RGBA16_FLOAT => "RGBA16Float",
            Self::RGBA32_UINT => "RGBA32Uint",
            Self::RGBA32_SINT => "RGBA32Sint",
            Self::RGBA32_FLOAT => "RGBA32Float",
            Self::BC5_RG_UNORM => "BC5_RGUnorm",
            Self::BC7_RGBA_UNORM => "BC7_RGBAUnorm",
            Self::ASTC_4X4_LDR => "ASTC_4x4_LDR",
            Self::DEPTH16_UNORM => "Depth16Unorm",
            Self::DEPTH32_FLOAT => "Depth32Float",
            Self::DEPTH32_FLOAT_STENCIL8 => "Depth32Float_Stencil8",
            Self(v) => return write!(f, "MtlFmt({v})"),
        };
        f.write_str(name)
    }
}

relax_api::option_layouts! { MtlFmt }

/// The Metal pixel format of a HAL format.
pub fn mtl_format(f: u32) -> Option<MtlFmt> {
    Some(match f {
        format::RGBA8 => MtlFmt::RGBA8_UNORM,
        format::RGBA8_SRGB => MtlFmt::RGBA8_UNORM_SRGB,
        format::BGRA8 => MtlFmt::BGRA8_UNORM,
        format::R8 => MtlFmt::R8_UNORM,
        format::RG8 => MtlFmt::RG8_UNORM,
        format::RGBA16F => MtlFmt::RGBA16_FLOAT,
        format::RGBA32F => MtlFmt::RGBA32_FLOAT,
        format::DEPTH32F => MtlFmt::DEPTH32_FLOAT,
        format::DEPTH24_STENCIL8 | format::DEPTH32F_STENCIL8 => MtlFmt::DEPTH32_FLOAT_STENCIL8,
        format::DEPTH16 => MtlFmt::DEPTH16_UNORM,
        format::R32F => MtlFmt::R32_FLOAT,
        format::RG16F => MtlFmt::RG16_FLOAT,
        format::R16F => MtlFmt::R16_FLOAT,
        format::RG32F => MtlFmt::RG32_FLOAT,
        format::RGBA8_SNORM => MtlFmt::RGBA8_SNORM,
        format::RGB10A2UNORM => MtlFmt::RGB10A2_UNORM,
        format::RG11B10F => MtlFmt::RG11B10_FLOAT,
        format::R32UINT => MtlFmt::R32_UINT,
        format::R32SINT => MtlFmt::R32_SINT,
        format::RGBA32UINT => MtlFmt::RGBA32_UINT,
        format::RGBA32SINT => MtlFmt::RGBA32_SINT,
        format::BC7 => MtlFmt::BC7_RGBA_UNORM,
        format::BC5 => MtlFmt::BC5_RG_UNORM,
        format::ASTC4X4 => MtlFmt::ASTC_4X4_LDR,
        format::R8_SNORM => MtlFmt::R8_SNORM,
        format::R8_UINT => MtlFmt::R8_UINT,
        format::R8_SINT => MtlFmt::R8_SINT,
        format::RG8_SNORM => MtlFmt::RG8_SNORM,
        format::RG8_UINT => MtlFmt::RG8_UINT,
        format::RG8_SINT => MtlFmt::RG8_SINT,
        format::R16_UINT => MtlFmt::R16_UINT,
        format::R16_SINT => MtlFmt::R16_SINT,
        format::RG16_UINT => MtlFmt::RG16_UINT,
        format::RG16_SINT => MtlFmt::RG16_SINT,
        format::RGBA8_UINT => MtlFmt::RGBA8_UINT,
        format::RGBA8_SINT => MtlFmt::RGBA8_SINT,
        format::RGBA16_UINT => MtlFmt::RGBA16_UINT,
        format::RGBA16_SINT => MtlFmt::RGBA16_SINT,
        format::RG32_UINT => MtlFmt::RG32_UINT,
        format::RG32_SINT => MtlFmt::RG32_SINT,
        format::RGB10A2_UINT => MtlFmt::RGB10A2_UINT,
        format::RGB9E5_FLOAT => MtlFmt::RGB9E5_FLOAT,
        format::BGRA8_SRGB => MtlFmt::BGRA8_UNORM_SRGB,
        _ => return None,
    })
}

/// The storage of a texture.
pub struct Tex {
    pub gen: u32,
    /// Whole paints of this storage since it was made or since a paint of it left a draw out.
    pub painted: u32,
    pub obj: RcObjcId,
    /// the IOSurface a shared texture is backed by (kept alive here)
    pub surface: Option<IOSurfaceRef>,
    pub surface_id: IOSurfaceID,
    /// the newest command buffer that bound it
    pub last_bound: u64,
    /// CoreVideo objects the texture is a view of (a decoded video frame): released with it
    pub _keep: Option<Box<dyn std::any::Any + Send>>,
    /// the multisampled image an MSAA pass into it draws in ([`twin`]): goes with it
    pub msaa: Option<Twin>,
    pub mip_views: crate::FastMap<[u32; 2], RcObjcId>,
}

impl Tex {
    pub fn mip_view(&mut self, range: [u32; 2]) -> Option<ObjcId> {
        if let Some(view) = self.mip_views.get(&range) { return Some(view.as_id()); }
        let obj = self.obj.as_id();
        let [base, count] = range.map(u64::from);
        // SAFETY: obj is the owned MTLTexture. Both ranges are within its levels and slices.
        let view = unsafe {
            let levels: u64 = msg_send![obj, mipmapLevelCount];
            if count == 0 || base + count > levels { return None; }
            if base == 0 && count == levels { return Some(obj); }
            let pixel: u64 = msg_send![obj, pixelFormat];
            let kind: u64 = msg_send![obj, textureType];
            let layers: u64 = msg_send![obj, arrayLength];
            let slices = if kind == MTLTextureType::Cube as u64 { layers * 6 } else { layers };
            let levels = NSRange { location: base, length: count };
            let slices = NSRange { location: 0, length: slices };
            msg_send![obj, newTextureViewWithPixelFormat: pixel textureType: kind levels: levels slices: slices]
        };
        let view = RcObjcId::from_owned(NonNull::new(view)?);
        let id = view.as_id();
        self.mip_views.insert(range, view);
        Some(id)
    }
}

/// The multisampled image of an attachment an MSAA pass (`Pass::samples`) draws in and resolves
/// into the attachment at its end. A pass that loads continues it (the second eye of a
/// side-by-side target), not what another pass wrote into the attachment. A pass whose twins are
/// transient (`exec::twins_kept` false) never stores them; their storage is private memory all
/// the same, never memoryless: a pass with more geometry than the GPU bins at once spills its
/// samples mid-pass, and Metal fails a command buffer whose memoryless attachments would have to
/// take that.
pub struct Twin {
    samples: u8,
    /// the attachment level's width and height, the pixel format, slices and level it was made for
    shape: [u64; 5],
    obj: RcObjcId,
    /// it holds what was last drawn into the attachment (an MSAA pass stored it); a pass drawn
    /// single sampled into the attachment, or a new twin, does not
    pub kept: bool,
}

/// The twin of level `mip` of attachment `of` at `samples` per pixel, kept in `slot`: made there
/// when the slot has none of that shape (the level's size, the format, slices and level, the
/// samples). Answers the twin and, when it was made now, its bytes (else 0).
pub fn twin(device: ObjcId, of: ObjcId, samples: u8, mip: u64, slot: &mut Option<Twin>) -> Option<(ObjcId, u64)> {
    let (w, h, pixel, kind, layers): (u64, u64, u64, u64, u64) =
        unsafe { (msg_send![of, width], msg_send![of, height], msg_send![of, pixelFormat], msg_send![of, textureType], msg_send![of, arrayLength]) };
    let (w, h) = (w.checked_shr(mip as u32).unwrap_or(0).max(1), h.checked_shr(mip as u32).unwrap_or(0).max(1));
    // a cube's faces are the twin's slices; a pass draws in one slice and resolves into its own
    let slices = if kind == MTLTextureType::Cube as u64 { 6 } else { layers.max(1) };
    let shape = [w, h, pixel, slices, mip];
    if let Some(t) = slot.as_ref().filter(|t| t.samples == samples && t.shape == shape) {
        return Some((t.obj.as_id(), 0));
    }
    *slot = None;
    let descriptor = RcObjcId::from_owned(NonNull::new(unsafe { msg_send![class!(MTLTextureDescriptor), new] })?);
    let d = descriptor.as_id();
    let texture_type = if slices > 1 { MTLTextureType::D2MultisampleArray } else { MTLTextureType::D2Multisample };
    unsafe {
        let _: () = msg_send![d, setTextureType: texture_type];
        let _: () = msg_send![d, setSampleCount: samples as u64];
        let _: () = msg_send![d, setWidth: w];
        let _: () = msg_send![d, setHeight: h];
        if slices > 1 {
            let _: () = msg_send![d, setArrayLength: slices];
        }
        let _: () = msg_send![d, setPixelFormat: pixel];
        let _: () = msg_send![d, setUsage: MTLTextureUsage::RenderTarget as u64];
        let _: () = msg_send![d, setStorageMode: MTLStorageMode::Private];
    }
    let obj = RcObjcId::from_owned(NonNull::new(unsafe { msg_send![device, newTextureWithDescriptor: d] })?);
    let made = (obj.as_id(), allocated_size(obj.as_id()));
    *slot = Some(Twin { samples, shape, obj, kept: false });
    Some(made)
}

// SAFETY: a Metal texture and a CF surface are usable from any thread
unsafe impl Send for Tex {}

impl Drop for Tex {
    fn drop(&mut self) {
        if let Some(s) = self.surface.take() {
            unsafe { CFRelease(s) };
        }
    }
}

fn nsnumber(v: u64) -> ObjcId {
    unsafe { msg_send![class!(NSNumber), numberWithUnsignedInteger: v] }
}

fn set(dict: ObjcId, key: &str, value: ObjcId) {
    unsafe {
        let _: () = msg_send![dict, setObject: value forKey: str_to_nsstring(key)];
    }
}

/// Creates the storage of a HAL texture. `label` names it in GPU tools.
pub fn create_texture(device: ObjcId, t: &TextureObj, gen: u32, label: &str) -> Result<Tex, String> {
    let Some(pixel) = mtl_format(t.format) else { return Err(format!("no Metal format for {}", format::name(t.format))) };
    let (render, sampled, shared) = (t.usage & usage::RENDER_TARGET != 0, t.usage & usage::SAMPLED != 0, t.usage & usage::SHARED != 0);
    let depth = format::is_depth(t.format);
    let descriptor = RcObjcId::from_owned(NonNull::new(unsafe { msg_send![class!(MTLTextureDescriptor), new] }).ok_or("no texture descriptor")?);
    let d = descriptor.as_id();
    let texture_type = if t.is_volume() {
        MTLTextureType::D3
    } else if t.is_cube() {
        MTLTextureType::Cube
    } else if t.depth > 1 || t.usage & usage::ARRAY != 0 {
        // An array of one layer is still an array: a shader that declares a
        // texture array cannot sample a plain 2D texture.
        MTLTextureType::D2Array
    } else {
        MTLTextureType::D2
    };
    let mut usage_bits = if t.usage & usage::STORAGE != 0 { MTLTextureUsage::ShaderWrite as u64 } else { 0u64 };
    if render {
        usage_bits |= MTLTextureUsage::RenderTarget as u64;
        // a colour target is always readable (blits, later passes); depth only when sampled
        if !depth || sampled {
            usage_bits |= MTLTextureUsage::ShaderRead as u64;
        }
        // a mip chain of 8-bit (display-encoded) pixels is built through an sRGB view of the
        // target, so its levels average light
        if t.auto_mips() {
            usage_bits |= MTLTextureUsage::PixelFormatView as u64;
        }
    } else {
        usage_bits |= MTLTextureUsage::ShaderRead as u64;
    }
    unsafe {
        let _: () = msg_send![d, setTextureType: texture_type];
        let _: () = msg_send![d, setWidth: t.w as u64];
        let _: () = msg_send![d, setHeight: t.h as u64];
        let spatial_depth = if t.is_volume() { u64::from(t.depth) } else { 1 };
        let _: () = msg_send![d, setDepth: spatial_depth];
        if texture_type == MTLTextureType::D2Array {
            let _: () = msg_send![d, setArrayLength: t.depth as u64];
        }
        let _: () = msg_send![d, setMipmapLevelCount: t.mips as u64];
        let _: () = msg_send![d, setPixelFormat: pixel.0];
        let _: () = msg_send![d, setUsage: usage_bits];
    }
    let (texture, surface, surface_id): (ObjcId, Option<IOSurfaceRef>, IOSurfaceID) = if shared {
        if t.format != format::BGRA8 {
            return Err("a shared texture is BGRA8".into());
        }
        let props: ObjcId = unsafe { msg_send![class!(NSMutableDictionary), new] };
        set(props, "IOSurfaceWidth", nsnumber(t.w as u64));
        set(props, "IOSurfaceHeight", nsnumber(t.h as u64));
        set(props, "IOSurfaceBytesPerElement", nsnumber(4));
        // aligned to 16 bytes as Metal requires
        set(props, "IOSurfaceBytesPerRow", nsnumber(((t.w as u64) * 4 + 15) & !15));
        // 'BGRA'
        set(props, "IOSurfacePixelFormat", nsnumber(0x42475241));
        let yes: ObjcId = unsafe { msg_send![class!(NSNumber), numberWithBool: true] };
        // GL interop of the importers
        set(props, "IOSurfaceOpenGLESTextureCompatibility", yes);
        set(props, "IOSurfaceOpenGLESFBOCompatibility", yes);
        // the global id other processes look it up by
        set(props, "IOSurfaceIsGlobal", yes);
        let surface = unsafe { IOSurfaceCreate(props) };
        unsafe {
            let _: () = msg_send![props, release];
        }
        if surface.is_null() {
            return Err(format!("IOSurface {}x{} could not be created", t.w, t.h));
        }
        let id = unsafe { IOSurfaceGetID(surface) };
        unsafe {
            let _: () = msg_send![d, setStorageMode: MTLStorageMode::Private];
        }
        let texture: ObjcId = unsafe { msg_send![device, newTextureWithDescriptor: d iosurface: surface plane: 0u64] };
        if texture.is_null() {
            unsafe { CFRelease(surface) };
            return Err("a Metal texture over the IOSurface could not be created".into());
        }
        (texture, Some(surface), id)
    } else {
        // Private: written by the GPU (render targets) or by blits on the queue (uploads), so
        // hazard tracking orders every writer against every reader
        unsafe {
            let _: () = msg_send![d, setStorageMode: MTLStorageMode::Private];
        }
        let texture: ObjcId = unsafe { msg_send![device, newTextureWithDescriptor: d] };
        if texture.is_null() {
            return Err(format!("a {}x{} {} texture could not be allocated", t.w, t.h, format::name(t.format)));
        }
        (texture, None, 0)
    };
    unsafe {
        let _: () = msg_send![texture, setLabel: str_to_nsstring(label)];
    }
    Ok(Tex { gen, painted: 0, obj: RcObjcId::from_owned(NonNull::new(texture).expect("checked")), surface, surface_id, last_bound: 0, _keep: None, msaa: None, mip_views: Default::default() })
}

/// A texture over an IOSurface another process (or the host) owns, found by its global id:
/// the whole BGRA surface, one plane of a biplanar 4:2:0 picture, or a single-channel
/// depth or confidence map.
pub fn import_surface(device: ObjcId, id: IOSurfaceID, gen: u32, kind: u32) -> Option<(Tex, u32, u32, u32)> {
    let (plane, pixel_format, fmt) = match kind {
        texture_handle::NATIVE => (0usize, MTLPixelFormat::BGRA8Unorm, format::BGRA8),
        texture_handle::LUMA => (0, MTLPixelFormat::R8Unorm, format::R8),
        texture_handle::CHROMA => (1, MTLPixelFormat::RG8Unorm, format::RG8),
        texture_handle::DEPTH_METRES => (0, MTLPixelFormat::R32Float, format::R32F),
        texture_handle::CONFIDENCE => (0, MTLPixelFormat::R8Unorm, format::R8),
        _ => return None,
    };
    let surface = unsafe { IOSurfaceLookup(id) };
    if surface.is_null() {
        return None;
    }
    let (w, h) = unsafe {
        match (kind, IOSurfaceGetPlaneCount(surface)) {
            // A nonplanar CVPixelBuffer stores its dimensions on the surface itself.
            (texture_handle::NATIVE, _) | (texture_handle::DEPTH_METRES | texture_handle::CONFIDENCE, 0) =>
                (IOSurfaceGetWidth(surface) as u64, IOSurfaceGetHeight(surface) as u64),
            (texture_handle::LUMA | texture_handle::CHROMA, 2) | (texture_handle::DEPTH_METRES | texture_handle::CONFIDENCE, 1) =>
                (IOSurfaceGetWidthOfPlane(surface, plane) as u64, IOSurfaceGetHeightOfPlane(surface, plane) as u64),
            _ => {
                CFRelease(surface);
                return None;
            }
        }
    };
    let Some(descriptor) = NonNull::new(unsafe { msg_send![class!(MTLTextureDescriptor), new] }) else {
        unsafe { CFRelease(surface) };
        return None;
    };
    let descriptor = RcObjcId::from_owned(descriptor);
    let d = descriptor.as_id();
    unsafe {
        let _: () = msg_send![d, setTextureType: MTLTextureType::D2];
        let _: () = msg_send![d, setWidth: w];
        let _: () = msg_send![d, setHeight: h];
        let _: () = msg_send![d, setDepth: 1u64];
        let _: () = msg_send![d, setStorageMode: MTLStorageMode::Private];
        let usage = if kind == texture_handle::NATIVE { MTLTextureUsage::RenderTarget as u64 | MTLTextureUsage::ShaderRead as u64 } else { MTLTextureUsage::ShaderRead as u64 };
        let _: () = msg_send![d, setUsage: usage];
        let _: () = msg_send![d, setPixelFormat: pixel_format];
    }
    let texture: ObjcId = unsafe { msg_send![device, newTextureWithDescriptor: d iosurface: surface plane: plane as u64] };
    let Some(texture) = NonNull::new(texture) else {
        unsafe { CFRelease(surface) };
        return None;
    };
    Some((Tex { gen, painted: 0, obj: RcObjcId::from_owned(texture), surface: Some(surface), surface_id: id, last_bound: 0, _keep: None, msaa: None, mip_views: Default::default() }, w as u32, h as u32, fmt))
}

/// What the device holds for a texture.
pub fn allocated_size(object: ObjcId) -> u64 {
    unsafe { msg_send![object, allocatedSize] }
}

// ------------------------------------------------------------------ buffers

/// A shared-storage buffer. APPEND updates write unused ranges directly. Other CPU updates
/// copy on write while an earlier command buffer may still read the buffer.
pub struct Buf {
    pub gen: u32,
    pub buffer: RcObjcId,
    pub contents: *mut u8,
    pub size: u64,
    /// the newest command buffer that bound it
    pub last_bound: u64,
    pub evictable: bool,
}

// SAFETY: a shared Metal buffer's memory is usable from any thread
unsafe impl Send for Buf {}

impl Buf {
    pub fn new(device: ObjcId, gen: u32, size: u64) -> Option<Buf> {
        let alloc = size.max(16).checked_add(3)? / 4 * 4;
        let buffer = RcObjcId::from_owned(NonNull::new(unsafe { msg_send![device, newBufferWithLength: alloc options: MTLResourceOptions::StorageModeShared] })?);
        let contents: *mut u8 = unsafe { msg_send![buffer.as_id(), contents] };
        if contents.is_null() {
            return None;
        }
        Some(Buf { gen, buffer, contents, size, last_bound: 0, evictable: false })
    }

    pub fn allocated(&self) -> u64 {
        allocated_size(self.buffer.as_id())
    }
}

/// Whether the buffer may be written in place: no command buffer that bound it is still pending.
pub fn writable_in_place(b: &Buf, completed: u64) -> bool {
    b.last_bound <= completed
}

pub fn fill(b: &mut Buf, off: u64, data: &[u8]) -> Result<(), String> {
    if off.checked_add(data.len() as u64).is_none_or(|end| end > b.size) {
        return Err(format!("Metal buffer upload offset={off} bytes={} exceeds mapped buffer size={}", data.len(), b.size));
    }
    // SAFETY: the checked range is inside this allocation.
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), b.contents.add(off as usize), data.len()) };
    Ok(())
}

/// A fresh buffer holding the old one's bytes, for a write that cannot go in place.
pub fn copy_on_write(device: ObjcId, old: &Buf, covers_all: bool) -> Option<Buf> {
    let mut new = Buf::new(device, old.gen, old.size)?;
    if !covers_all {
        // SAFETY: both allocations are at least `size` bytes
        unsafe { std::ptr::copy_nonoverlapping(old.contents, new.contents, old.size as usize) };
    }
    new.evictable = old.evictable;
    Some(new)
}

/// Bytes of one row of a `w`-texel-wide rect (whole 4x4 blocks for the block formats), and the
/// rows the rect spans.
pub fn row_layout(fmt: u32, w: u32, h: u32) -> (u64, u64) {
    if format::is_block(fmt) {
        ((w as u64).div_ceil(4) * 16, (h as u64).div_ceil(4))
    } else {
        (w as u64 * format::texel_bytes(fmt), h as u64)
    }
}

/// `MTLBlitOption`s that pick the depth or the stencil plane of a depth-stencil texture.
pub const BLIT_DEPTH_FROM_DEPTH_STENCIL: u64 = 1;
pub const BLIT_STENCIL_FROM_DEPTH_STENCIL: u64 = 2;

/// An upload waiting for the next blit encoder.
pub struct Upload {
    pub texture: RcObjcId,
    pub staging: ObjcId,
    pub offset: u64,
    pub bytes_per_row: u64,
    pub rows: u64,
    pub size: [u64; 3],
    pub mip: u64,
    pub layer: u64,
    pub origin: [u64; 3],
    /// the `MTLBlitOption` that picks a depth-stencil texture's plane (0: the whole texel)
    pub option: u64,
}

/// Encodes uploads on one blit encoder of `cb`.
pub fn encode_uploads(cb: ObjcId, uploads: &mut Vec<Upload>) {
    if uploads.is_empty() {
        return;
    }
    unsafe {
        let blit: ObjcId = msg_send![cb, blitCommandEncoder];
        for u in uploads.drain(..) {
            let size = MTLSize { width: u.size[0], height: u.size[1], depth: u.size[2] };
            let origin = MTLOrigin { x: u.origin[0], y: u.origin[1], z: u.origin[2] };
            let _: () = msg_send![blit,
                copyFromBuffer: u.staging
                sourceOffset: u.offset
                sourceBytesPerRow: u.bytes_per_row
                sourceBytesPerImage: u.bytes_per_row * u.rows
                sourceSize: size
                toTexture: u.texture.as_id()
                destinationSlice: u.layer
                destinationLevel: u.mip
                destinationOrigin: origin
                options: u.option];
        }
        let _: () = msg_send![blit, endEncoding];
    }
}
