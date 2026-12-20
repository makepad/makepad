//! Textures and buffers: the D3D11 objects behind the session tables' ids. Moved from
//! os/windows/d3d11.rs (`CxTexture::update_vec_texture` / `update_render_target` /
//! `update_depth_stencil`, `D3d11Buffer`); views are made with the resource. A resource's COM
//! objects are released when the last `Arc` goes: a frame in flight keeps what it bound.

use super::device::{dxgi, hr, Device};
use crate::session::TextureObj;
use crate::types::*;
use makepad_windows_sys::Win32::Graphics::Direct3D::*;
use makepad_windows_sys::Win32::Graphics::Direct3D11::*;
use makepad_windows_sys::Win32::Graphics::Dxgi::Common::*;
use crate::ledger::{Charge, Pool};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

/// Shapes a texture is sampled as (`hlsl::HlslPipeline::textures`).
pub mod shape {
    pub const TEX2D: u32 = 0;
    pub const CUBE: u32 = 1;
    pub const ARRAY: u32 = 2;
    pub const DEPTH: u32 = 3;
    pub const DEPTH_ARRAY: u32 = 4;
    pub const UINT: u32 = 5;
}

/// A texture shared with another process (HOSTED windows): a named NT handle and its keyed mutex.
/// Both sides take key 0 around their GPU use: never waiting (a busy image is retried later).
pub struct Shared {
    /// the wire handle: (pid << 32 | serial), naming `Local\makepad-hal-<pid>-<serial>`
    pub key: u64,
    /// the owner's NT handle (keeps the name alive); none on the importing side
    handle: Option<makepad_windows_sys::Win32::Foundation::HANDLE>,
    pub mutex: makepad_windows_sys::Win32::Graphics::Dxgi::IDXGIKeyedMutex,
}

// SAFETY: the NT handle is a process-wide kernel object reference
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = makepad_windows_sys::Win32::Foundation::CloseHandle(h);
            }
        }
    }
}

/// The NT object name of a shared texture's wire handle.
pub fn shared_name(key: u64) -> Vec<u16> {
    format!("Local\\makepad-hal-{}-{}", key >> 32, key & 0xffff_ffff).encode_utf16().chain(std::iter::once(0)).collect()
}

impl Shared {
    /// Takes the image for this side's GPU use without waiting; false when the other side holds it.
    pub fn acquire(&self) -> bool {
        // WAIT_TIMEOUT / WAIT_ABANDONED are success codes: read the HRESULT itself
        let hr = unsafe { (self.mutex.vtable().AcquireSync)(self.mutex.as_raw(), 0, 0) };
        hr.0 == 0
    }
    /// Gives the image back after the GPU commands that use it were issued.
    pub fn release(&self) {
        unsafe {
            let _ = self.mutex.ReleaseSync(0);
        }
    }
}

pub struct Texture {
    pub dev: Arc<Device>,
    pub desc: TextureObj,
    pub res: ID3D11Texture2D,
    pub uav: Option<ID3D11UnorderedAccessView>,
    /// render-target views, one per (mip, layer) in `target_view` order (colour render targets)
    pub rtv: Vec<ID3D11RenderTargetView>,
    /// depth views, one per (mip, layer) in `target_view` order (depth targets)
    pub dsv: Vec<ID3D11DepthStencilView>,
    /// shader-resource views by shape, made on first use
    srv: Mutex<Vec<(u32, ID3D11ShaderResourceView)>>,
    pub bytes: u64,
    /// made with D3D11_RESOURCE_MISC_TEXTURECUBE
    pub cube: bool,
    pub shared: Option<Shared>,
    /// the backend pool a texture the backend made for itself is charged to (`in_pool`)
    pool: OnceLock<Charge>,
}

impl Texture {
    /// Charges this texture to a backend pool: a ledger row of its own (`Ledger::set_pools`).
    pub fn in_pool(self: Arc<Self>, pool: Pool) -> Arc<Self> {
        let _ = self.pool.set(self.dev.pools.charge(pool, self.bytes));
        self
    }

    pub fn new(dev: Arc<Device>, desc: TextureObj) -> Result<Arc<Texture>, String> {
        let fmt = dxgi(desc.format).ok_or_else(|| format!("format {} has no D3D11 equivalent", format::name(desc.format)))?;
        if desc.w == 0 || desc.h == 0 {
            return Err("zero-sized texture".into());
        }
        let depth = format::is_depth(desc.format);
        let target = desc.usage & usage::RENDER_TARGET != 0;
        let layers = desc.depth.max(1);
        // a six-layer sampled colour texture is a cube when the app samples it so; D3D11 needs
        // the flag at creation, and a cube-capable texture can still be viewed as an array
        let cube = desc.is_cube();
        let mut bind = D3D11_BIND_SHADER_RESOURCE.0 as u32;
        if target {
            bind |= if depth { D3D11_BIND_DEPTH_STENCIL.0 as u32 } else { D3D11_BIND_RENDER_TARGET.0 as u32 };
        }
        if desc.usage & usage::STORAGE != 0 { bind |= 0x80 as u32; }
        let mips = desc.mips.max(1);
        let shared = desc.usage & usage::SHARED != 0;
        let nv12 = desc.format == format::NV12;
        if shared && (depth || !(desc.format == format::BGRA8 || nv12) || layers != 1 || mips != 1) {
            return Err("only single-level BGRA8 or NV12 textures are shared".into());
        }
        if nv12 && (desc.w % 2 != 0 || desc.h % 2 != 0 || layers != 1 || mips != 1) {
            return Err(format!("an NV12 texture is single-level with an even size, not {}x{}", desc.w, desc.h));
        }
        let mut misc = if cube { D3D11_RESOURCE_MISC_TEXTURECUBE.0 as u32 } else { 0 };
        if shared {
            misc |= (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32;
            bind |= D3D11_BIND_RENDER_TARGET.0 as u32;
        }
        if desc.can_generate_mips() && target {
            misc |= D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32;
        }
        let td = D3D11_TEXTURE2D_DESC {
            Width: desc.w,
            Height: desc.h,
            MipLevels: mips,
            ArraySize: layers,
            Format: fmt.resource,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: misc,
        };
        let mut res = None;
        unsafe { dev.device.CreateTexture2D(&td, None, Some(&mut res)) }
            .map_err(|e| hr(&format!("CreateTexture2D {}x{}x{} {} mips {}", desc.w, desc.h, layers, format::name(desc.format), mips), e))?;
        let res: ID3D11Texture2D = res.ok_or("CreateTexture2D returned nothing")?;
        let mut uav = None;
        if desc.usage & usage::STORAGE != 0 {
            let mut view = D3D11_UNORDERED_ACCESS_VIEW_DESC { Format: fmt.resource, ViewDimension: D3D11_UAV_DIMENSION(4), ..Default::default() };
            view.Anonymous.Texture2D = D3D11_TEX2D_UAV { MipSlice: 0 };
            unsafe { dev.device.CreateUnorderedAccessView(res.as_ID3D11Resource(), Some(&view), Some(&mut uav)) }.map_err(|e| hr("storage texture UAV", e))?;
        }
        let shared = if shared { Some(export(&res)?) } else { None };
        let target = target || shared.is_some();
        let mut rtv = Vec::new();
        let mut dsv = Vec::new();
        if target && nv12 {
            // a render target view per plane (a pass's layer picks it): luma R8, chroma RG8
            for plane_format in [DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM] {
                let mut d = D3D11_RENDER_TARGET_VIEW_DESC { Format: plane_format, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D, Anonymous: Default::default() };
                d.Anonymous.Texture2D = D3D11_TEX2D_RTV { MipSlice: 0 };
                let mut v = None;
                unsafe { dev.device.CreateRenderTargetView(res.as_ID3D11Resource(), Some(&d), Some(&mut v)) }.map_err(|e| hr("CreateRenderTargetView(NV12 plane)", e))?;
                rtv.push(v.ok_or("CreateRenderTargetView returned nothing")?);
            }
        } else if target {
            for mip in 0..mips {
                for layer in 0..layers {
                    // SAFETY: `res` is a live texture of `dev` with `mips` levels and `layers` slices, and
                    // each view desc names one of them in the view format of its resource format.
                    unsafe {
                        if depth {
                            let mut d = D3D11_DEPTH_STENCIL_VIEW_DESC { Format: fmt.dsv, ViewDimension: D3D11_DSV_DIMENSION_TEXTURE2DARRAY, Flags: 0, Anonymous: Default::default() };
                            d.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_DSV { MipSlice: mip, FirstArraySlice: layer, ArraySize: 1 };
                            let mut v = None;
                            dev.device.CreateDepthStencilView(res.as_ID3D11Resource(), Some(&d), Some(&mut v)).map_err(|e| hr("CreateDepthStencilView", e))?;
                            dsv.push(v.ok_or("CreateDepthStencilView returned nothing")?);
                        } else {
                            let mut d = D3D11_RENDER_TARGET_VIEW_DESC { Format: fmt.rtv, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2DARRAY, Anonymous: Default::default() };
                            d.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_RTV { MipSlice: mip, FirstArraySlice: layer, ArraySize: 1 };
                            let mut v = None;
                            dev.device.CreateRenderTargetView(res.as_ID3D11Resource(), Some(&d), Some(&mut v)).map_err(|e| hr("CreateRenderTargetView", e))?;
                            rtv.push(v.ok_or("CreateRenderTargetView returned nothing")?);
                        }
                    }
                }
            }
        }
        let bytes = crate::backend::exec::texture_bytes(desc.format, desc.w, desc.h, layers, mips);
        Ok(Arc::new(Texture { dev, desc, res, uav, rtv, dsv, srv: Mutex::new(Vec::new()), bytes, cube, shared, pool: OnceLock::new() }))
    }

    /// Opens another process's shared texture by its wire handle.
    pub fn import(dev: Arc<Device>, key: u64) -> Result<Arc<Texture>, String> {
        let dev1 = unsafe { ID3D11Device1::query(dev.device.as_raw()) }.map_err(|e| hr("ID3D11Device1", e))?;
        let name = shared_name(key);
        let access = (makepad_windows_sys::Win32::Graphics::Dxgi::DXGI_SHARED_RESOURCE_READ.0 | makepad_windows_sys::Win32::Graphics::Dxgi::DXGI_SHARED_RESOURCE_WRITE.0) as u32;
        let res = unsafe { dev1.OpenSharedResourceByName(makepad_windows_sys::core::PCWSTR(name.as_ptr()), access, &ID3D11Texture2D::IID) }
            .and_then(|raw| unsafe { ID3D11Texture2D::from_raw(raw) })
            .map_err(|e| hr(&format!("OpenSharedResourceByName {key:#x}"), e))?;
        let mut td = D3D11_TEXTURE2D_DESC::default();
        unsafe { res.GetDesc(&mut td) };
        if td.Format != DXGI_FORMAT_B8G8R8A8_UNORM || td.ArraySize != 1 || td.MipLevels != 1 {
            return Err(format!("shared texture {key:#x} is not single-level BGRA8"));
        }
        let mutex = unsafe { makepad_windows_sys::Win32::Graphics::Dxgi::IDXGIKeyedMutex::query(res.as_raw()) }.map_err(|e| hr("IDXGIKeyedMutex", e))?;
        let mut rtv = Vec::new();
        let mut v = None;
        unsafe { dev.device.CreateRenderTargetView(res.as_ID3D11Resource(), None, Some(&mut v)) }.map_err(|e| hr("CreateRenderTargetView(shared)", e))?;
        rtv.push(v.ok_or("CreateRenderTargetView returned nothing")?);
        let desc = TextureObj { format: format::BGRA8, w: td.Width, h: td.Height, depth: 1, mips: 1, usage: usage::SAMPLED | usage::RENDER_TARGET,
            bytes: 0, imported: true, uploaded: 0, lent: None };
        Ok(Arc::new(Texture { dev, desc, res, uav: None, rtv, dsv: Vec::new(), srv: Mutex::new(Vec::new()), bytes: 0, cube: false,
            shared: Some(Shared { key, handle: None, mutex }), pool: OnceLock::new() }))
    }

    /// A texture made elsewhere (the media module's present textures): `res` is sampled as `fmt`
    /// at `w` x `h` (an NV12 resource viewed as R8 is its Y plane, as RG8 its UV plane).
    pub fn wrap(dev: Arc<Device>, res: ID3D11Texture2D, fmt: u32, w: u32, h: u32) -> Arc<Texture> {
        let desc = TextureObj { format: fmt, w, h, depth: 1, mips: 1, usage: usage::SAMPLED, bytes: format::level_bytes(fmt, w, h), imported: true, uploaded: 0, lent: None };
        let bytes = desc.bytes;
        Arc::new(Texture { dev, desc, res, uav: None, rtv: Vec::new(), dsv: Vec::new(), srv: Mutex::new(Vec::new()), bytes, cube: false, shared: None, pool: OnceLock::new() })
    }

    /// The view a draw samples this texture by, for the shape the pipeline declares.
    pub fn view(&self, shape: u32) -> Result<ID3D11ShaderResourceView, String> {
        let mut views = super::device::lock(&self.srv);
        if let Some((_, v)) = views.iter().find(|(s, _)| *s == shape) {
            return Ok(v.clone());
        }
        let fmt = dxgi(self.desc.format).ok_or("format without a view")?;
        let mips = self.desc.mips.max(1);
        let layers = self.desc.depth.max(1);
        let mut d = D3D11_SHADER_RESOURCE_VIEW_DESC { Format: fmt.srv, ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D, Anonymous: Default::default() };
        match shape {
            shape::CUBE => {
                if !self.cube {
                    return Err(format!("a {}x{}x{} texture sampled as a cube", self.desc.w, self.desc.h, layers));
                }
                d.ViewDimension = D3D_SRV_DIMENSION_TEXTURECUBE;
                d.Anonymous.TextureCube = D3D11_TEXCUBE_SRV { MostDetailedMip: 0, MipLevels: mips };
            }
            shape::ARRAY | shape::DEPTH_ARRAY => {
                d.ViewDimension = D3D_SRV_DIMENSION_TEXTURE2DARRAY;
                d.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_SRV { MostDetailedMip: 0, MipLevels: mips, FirstArraySlice: 0, ArraySize: layers };
            }
            _ => {
                d.Anonymous.Texture2D = D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: mips };
            }
        }
        let mut v = None;
        unsafe { self.dev.device.CreateShaderResourceView(self.res.as_ID3D11Resource(), Some(&d), Some(&mut v)) }.map_err(|e| hr("CreateShaderResourceView", e))?;
        let v = v.ok_or("CreateShaderResourceView returned nothing")?;
        views.push((shape, v.clone()));
        Ok(v)
    }

    /// The subresource index of `mip` of `layer`.
    pub fn sub(&self, mip: u32, layer: u32) -> u32 {
        mip + layer * self.desc.mips.max(1)
    }

    /// The index into `rtv`/`dsv` of `mip` of `layer` (of an NV12 target, `layer` is its plane).
    pub fn target_view(&self, mip: u32, layer: u32) -> usize {
        mip as usize * self.desc.depth.max(1) as usize + layer as usize
    }
}

pub struct Buffer {
    pub dev: Arc<Device>,
    pub buf: ID3D11Buffer,
    /// instance buffers: the word view the vertex shader reads records through
    pub words: Option<ID3D11ShaderResourceView>,
    pub uav: Option<ID3D11UnorderedAccessView>,
    pub size: u64,
    pub bytes: u64,
    pub kind: u16,
    dynamic_append: bool,
}

pub(super) fn supports_dynamic_append(dev: &Device) -> bool {
    // d3d11.h: D3D11_FEATURE_DATA_D3D11_OPTIONS is 14 BOOLs, and
    // MapNoOverwriteOnDynamicBufferSRV is the tenth. Our bindings omit this struct.
    const D3D11_FEATURE_D3D11_OPTIONS: D3D11_FEATURE = D3D11_FEATURE(5);
    let mut options = [0i32; 14];
    let queried = unsafe {
        dev.device.CheckFeatureSupport(D3D11_FEATURE_D3D11_OPTIONS, options.as_mut_ptr().cast(), std::mem::size_of_val(&options) as u32)
    };
    let supported = queried.is_ok() && options[9] != 0;
    let path = if supported { "Map(WRITE_DISCARD / WRITE_NO_OVERWRITE)" } else { "UpdateSubresource" };
    eprintln!("[hal-d3d11] APPEND instance buffers use {path}");
    supported
}

impl Buffer {
    /// A retained buffer of `kind` (`buffer_kind`). Uniform buffers are constant buffers (sized up
    /// to 16 bytes); instance buffers are read by the vertex shader as words.
    pub fn new(dev: Arc<Device>, kind: u16, size: u64) -> Result<Arc<Buffer>, String> {
        Self::retained(dev, kind, size, false)
    }

    pub fn retained(dev: Arc<Device>, kind: u16, size: u64, no_overwrite_srv: bool) -> Result<Arc<Buffer>, String> {
        let bytes = match kind & buffer_kind::KIND_MASK {
            buffer_kind::UNIFORM => size.max(16).div_ceil(16) * 16,
            _ => size.max(4).div_ceil(4) * 4,
        };
        if bytes > u32::MAX as u64 {
            return Err(format!("a {bytes}-byte buffer exceeds D3D11's 4 GiB resource limit"));
        }
        let bind = match kind & buffer_kind::KIND_MASK {
            buffer_kind::STORAGE => (0x80 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            buffer_kind::VERTEX => D3D11_BIND_VERTEX_BUFFER.0 as u32,
            buffer_kind::INDEX => D3D11_BIND_INDEX_BUFFER.0 as u32,
            buffer_kind::UNIFORM => D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            _ => D3D11_BIND_SHADER_RESOURCE.0 as u32,
        };
        let storage = kind & buffer_kind::KIND_MASK == buffer_kind::STORAGE;
        // D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS, DRAWINDIRECT_ARGS.
        let misc = if storage { 0x20 } else { 0 } | if kind & buffer_kind::INDIRECT != 0 { 0x10 } else { 0 };
        let instance = kind & buffer_kind::KIND_MASK == buffer_kind::INSTANCE;
        let dynamic_append = no_overwrite_srv && instance && kind & buffer_kind::APPEND != 0 && misc == 0;
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: bytes as u32,
            Usage: if dynamic_append { D3D11_USAGE_DYNAMIC } else { D3D11_USAGE_DEFAULT },
            BindFlags: bind,
            CPUAccessFlags: if dynamic_append { D3D11_CPU_ACCESS_WRITE.0 as u32 } else { 0 },
            MiscFlags: misc,
            StructureByteStride: 0,
        };
        let mut buf = None;
        unsafe { dev.device.CreateBuffer(&desc, None, Some(&mut buf)) }.map_err(|e| hr(&format!("CreateBuffer {bytes} bytes kind {kind}"), e))?;
        let buf: ID3D11Buffer = buf.ok_or("CreateBuffer returned nothing")?;
        let mut uav = None;
        let words = if storage {
            let mut view = D3D11_SHADER_RESOURCE_VIEW_DESC { Format: DXGI_FORMAT_R32_TYPELESS, ViewDimension: D3D_SRV_DIMENSION(11), ..Default::default() };
            view.Anonymous.BufferEx = D3D11_BUFFEREX_SRV { FirstElement: 0, NumElements: (bytes / 4) as u32, Flags: 1 };
            let mut srv = None;
            unsafe { dev.device.CreateShaderResourceView(buf.as_ID3D11Resource(), Some(&view), Some(&mut srv)) }.map_err(|e| hr("raw SRV", e))?;
            let mut view = D3D11_UNORDERED_ACCESS_VIEW_DESC { Format: DXGI_FORMAT_R32_TYPELESS, ViewDimension: D3D11_UAV_DIMENSION(1), ..Default::default() };
            view.Anonymous.Buffer = D3D11_BUFFER_UAV { FirstElement: 0, NumElements: (bytes / 4) as u32, Flags: 1 };
            unsafe { dev.device.CreateUnorderedAccessView(buf.as_ID3D11Resource(), Some(&view), Some(&mut uav)) }.map_err(|e| hr("raw UAV", e))?;
            srv
        } else if instance { Some(word_view(&dev, &buf, (bytes / 4) as u32)?) } else { None };
        Ok(Arc::new(Buffer { dev, buf, words, uav, size, bytes, kind, dynamic_append }))
    }

    pub fn update_parts<'a>(&self, parts: impl Iterator<Item = (u64, &'a [u8])>, driver_uploads: &mut u64) -> Result<(), String> {
        if self.dynamic_append {
            return write_mapped(&self.dev, &self.buf, self.size, parts, driver_uploads);
        }
        for (off, data) in parts { *driver_uploads += self.write(off, data); }
        Ok(())
    }

    pub fn write(&self, off: u64, data: &[u8]) -> u64 {
        if data.is_empty() {
            return 0;
        }
        // constant buffers are updated whole (D3D11 updates no part of one)
        if self.kind & buffer_kind::KIND_MASK == buffer_kind::UNIFORM {
            let mut whole = vec![0u8; self.bytes as usize];
            let end = (off as usize + data.len()).min(whole.len());
            whole[off as usize..end].copy_from_slice(&data[..end - off as usize]);
            unsafe { self.dev.ctx.UpdateSubresource(self.buf.as_ID3D11Resource(), 0, None, whole.as_ptr() as _, 0, 0) };
            return 1;
        }
        let bx = D3D11_BOX { left: off as u32, top: 0, front: 0, right: (off + data.len() as u64) as u32, bottom: 1, back: 1 };
        unsafe { self.dev.ctx.UpdateSubresource(self.buf.as_ID3D11Resource(), 0, Some(&bx), data.as_ptr() as _, 0, 0) };
        1
    }
}

/// Makes a texture made SHARED_NTHANDLE | SHARED_KEYEDMUTEX nameable by another process.
fn export(res: &ID3D11Texture2D) -> Result<Shared, String> {
    use makepad_windows_sys::Win32::Graphics::Dxgi::*;
    use std::sync::atomic::AtomicU32;
    static SERIAL: AtomicU32 = AtomicU32::new(1);
    let key = (std::process::id() as u64) << 32 | SERIAL.fetch_add(1, Ordering::Relaxed) as u64;
    let name = shared_name(key);
    let r1 = unsafe { IDXGIResource1::query(res.as_raw()) }.map_err(|e| hr("IDXGIResource1", e))?;
    let access = (DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0) as u32;
    let handle = unsafe { r1.CreateSharedHandle(None, access, Some(makepad_windows_sys::core::PCWSTR(name.as_ptr()))) }.map_err(|e| hr("CreateSharedHandle", e))?;
    let mutex = unsafe { IDXGIKeyedMutex::query(res.as_raw()) }.map_err(|e| hr("IDXGIKeyedMutex", e))?;
    Ok(Shared { key, handle: Some(handle), mutex })
}

/// A `Buffer<uint>` view of `count` words of `buf`.
pub fn word_view(dev: &Device, buf: &ID3D11Buffer, count: u32) -> Result<ID3D11ShaderResourceView, String> {
    let mut d = D3D11_SHADER_RESOURCE_VIEW_DESC { Format: DXGI_FORMAT_R32_UINT, ViewDimension: D3D_SRV_DIMENSION_BUFFER, Anonymous: Default::default() };
    d.Anonymous.Buffer = D3D11_BUFFER_SRV { Anonymous1: D3D11_BUFFER_SRV_0 { FirstElement: 0 }, Anonymous2: D3D11_BUFFER_SRV_1 { NumElements: count } };
    let mut v = None;
    unsafe { dev.device.CreateShaderResourceView(buf.as_ID3D11Resource(), Some(&d), Some(&mut v)) }.map_err(|e| hr("CreateShaderResourceView(words)", e))?;
    v.ok_or_else(|| "CreateShaderResourceView(words) returned nothing".into())
}

/// Uniform blocks bound through D3D11.1 constant-buffer windows, filled in one discard map.
pub struct Arena {
    pub buf: ID3D11Buffer,
    pub size: u64,
    _charge: Charge,
}

impl Arena {
    pub fn new(dev: &Device, size: u64) -> Result<Arena, String> {
        let size = size.max(64 * 1024).div_ceil(256) * 256;
        if size > u32::MAX as u64 {
            return Err(format!("a {size}-byte frame arena exceeds D3D11's resource limit"));
        }
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: size as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut buf = None;
        unsafe { dev.device.CreateBuffer(&desc, None, Some(&mut buf)) }.map_err(|e| hr("CreateBuffer(frame arena)", e))?;
        let buf: ID3D11Buffer = buf.ok_or("CreateBuffer(frame arena) returned nothing")?;
        Ok(Arena { buf, size, _charge: dev.pools.charge(Pool::UploadArena, size) })
    }

    /// Replaces the arena's contents with `bytes` (a discard map: frames in flight keep theirs).
    pub fn fill(&mut self, dev: &Device, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() { return Ok(()); }
        let padded = bytes.len().checked_next_multiple_of(256).ok_or("frame arena length overflow")?;
        if padded as u64 > self.size {
            *self = Arena::new(dev, (padded as u64).next_power_of_two())?;
        }
        let parts = std::iter::once((0, bytes));
        if padded == bytes.len() { return write_mapped(dev, &self.buf, self.size, parts, &mut 0); }
        let padding = &([0u8; 256])[..padded - bytes.len()];
        write_mapped(dev, &self.buf, self.size, parts.chain([(bytes.len() as u64, padding)]), &mut 0)
    }
}

/// Keep the mapping through gaps. A nonempty write at zero discards the previous contents.
fn write_mapped<'a>(dev: &Device, buf: &ID3D11Buffer, size: u64, parts: impl Iterator<Item = (u64, &'a [u8])>, driver_uploads: &mut u64) -> Result<(), String> {
    let mut parts = parts.filter(|(_, data)| !data.is_empty()).peekable();
    while let Some((mut off, mut data)) = parts.next() {
        let mode = if off == 0 { D3D11_MAP_WRITE_DISCARD } else { D3D11_MAP_WRITE_NO_OVERWRITE };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { dev.ctx.Map(buf.as_ID3D11Resource(), 0, mode, 0, Some(&mut mapped)) }.map_err(|e| hr("Map(dynamic buffer)", e))?;
        *driver_uploads += 1;
        let result = loop {
            if off.checked_add(data.len() as u64).is_none_or(|end| end > size) {
                break Err(format!("upload offset={off} bytes={} exceeds mapped buffer size={size}", data.len()));
            }
            // SAFETY: the checked range is inside the live write mapping.
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), mapped.pData.cast::<u8>().add(off as usize), data.len()); }
            let Some(next) = parts.next_if(|(off, _)| *off != 0) else { break Ok(()); };
            (off, data) = next;
        };
        unsafe { dev.ctx.Unmap(buf.as_ID3D11Resource(), 0); }
        result?;
    }
    Ok(())
}
