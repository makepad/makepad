//! The D3D11 device: factory, adapter, device and immediate context, the fixed-function states
//! every draw picks from, the HAL format map and the HLSL compile threads. Moved from
//! os/windows/d3d11.rs (`D3d11Cx::create_device_tier`, `CxOsPass::set_states`,
//! `texture_pixel_to_dx11_pixel`); the device is shared by every session of the process.
//!
//! The immediate context is multithread-protected: the HAL's submit path (under the HAL state
//! lock) records, and the completion worker polls queries and maps finished readbacks. Neither
//! waits for the other beyond the context's own per-call lock.

use crate::types::*;
use makepad_windows_sys::core::{BOOL, HRESULT};
use makepad_windows_sys::Win32::Graphics::Direct3D::*;
use makepad_windows_sys::Win32::Graphics::Direct3D11::*;
use makepad_windows_sys::Win32::Graphics::Dxgi::Common::*;
use makepad_windows_sys::Win32::Graphics::Dxgi::*;
use std::collections::{HashMap, VecDeque};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

relax_api::option_layouts! {
    Fmt,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn b(v: bool) -> BOOL {
    BOOL(v as i32)
}

pub(crate) fn hr(what: &str, e: HRESULT) -> String {
    format!("{what}: {e}")
}

/// The HLSL compile threads. They take jobs from one queue, so a long compile holds up only
/// the thread running it, never the jobs queued behind it. A job a frame draws goes ahead of
/// those no frame draws ([`CompilePool::hurry`]).
pub struct CompilePool {
    queue: Arc<(Mutex<CompileQueue>, Condvar)>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

type CompileJob = (usize, Box<dyn FnOnce() + Send>);

struct CompileQueue {
    /// jobs a frame draws, in the order they were wanted
    wanted: VecDeque<CompileJob>,
    jobs: VecDeque<CompileJob>,
    /// false once `stop` ran: later pushes are dropped
    open: bool,
}

impl CompilePool {
    pub fn new(name: &str, threads: usize) -> Result<Self, String> {
        let queue = Arc::new((Mutex::new(CompileQueue { wanted: VecDeque::new(), jobs: VecDeque::new(), open: true }), Condvar::new()));
        // a failed spawn drops `pool`: the threads already running end
        let mut pool = Self { queue, threads: Vec::new() };
        for i in 0..threads {
            let queue = pool.queue.clone();
            let thread = std::thread::Builder::new()
                .name(format!("{name}-{i}"))
                .spawn(move || {
                    let (jobs, wake) = &*queue;
                    loop {
                        let job = {
                            let mut q = lock(jobs);
                            loop {
                                let next = match q.wanted.pop_front() {
                                    Some(job) => Some(job),
                                    None => q.jobs.pop_front(),
                                };
                                if let Some((_, job)) = next { break job; }
                                if !q.open { return; }
                                q = wake.wait(q).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        job();
                    }
                })
                .map_err(|e| format!("{name}-{i}: {e}"))?;
            pool.threads.push(thread);
        }
        Ok(pool)
    }

    /// Queues `job` under `key` (what [`CompilePool::hurry`] names it by).
    pub fn push(&self, key: usize, job: impl FnOnce() + Send + 'static) {
        let (jobs, wake) = &*self.queue;
        let mut q = lock(jobs);
        if q.open {
            q.jobs.push_back((key, Box::new(job)));
            wake.notify_one();
        }
    }

    /// A frame draws what the job queued under `key` compiles: it goes ahead of every job no
    /// frame asked for. Nothing when it is running or done.
    pub fn hurry(&self, key: usize) {
        let (jobs, _) = &*self.queue;
        let mut q = lock(jobs);
        if let Some(job) = q.jobs.iter().position(|(k, _)| *k == key).and_then(|at| q.jobs.remove(at)) {
            q.wanted.push_back(job);
        }
    }

    /// The threads run the jobs queued so far and end; this returns once they have. Later
    /// pushes are dropped. The end of the process (`D3d11::before_exit`) and `Drop`.
    pub fn stop(&mut self) {
        let (jobs, wake) = &*self.queue;
        lock(jobs).open = false;
        wake.notify_all();
        for thread in self.threads.drain(..) {
            if thread.join().is_err() { eprintln!("[hal-d3d11] a compile thread panicked"); }
        }
    }
}

impl Drop for CompilePool {
    fn drop(&mut self) { self.stop(); }
}

/// How a HAL format is stored, viewed and sampled.
#[derive(Clone, Copy, Debug)]
pub struct Fmt {
    /// the resource format (typeless for depth, so it can be both a depth target and sampled)
    pub resource: DXGI_FORMAT,
    pub srv: DXGI_FORMAT,
    pub rtv: DXGI_FORMAT,
    pub dsv: DXGI_FORMAT,
}

pub fn dxgi(format: u32) -> Option<Fmt> {
    let plain = |f| Some(Fmt { resource: f, srv: f, rtv: f, dsv: DXGI_FORMAT_UNKNOWN });
    match format {
        format::RGBA8 => plain(DXGI_FORMAT_R8G8B8A8_UNORM),
        format::RGBA8_SRGB => plain(DXGI_FORMAT(29)), // DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        format::BGRA8 => plain(DXGI_FORMAT_B8G8R8A8_UNORM),
        format::R8 => plain(DXGI_FORMAT_R8_UNORM),
        format::RG8 => plain(DXGI_FORMAT_R8G8_UNORM),
        format::RGBA16F => plain(DXGI_FORMAT_R16G16B16A16_FLOAT),
        format::RGBA32F => plain(DXGI_FORMAT_R32G32B32A32_FLOAT),
        format::R32F => plain(DXGI_FORMAT_R32_FLOAT),
        format::RG16F => plain(DXGI_FORMAT_R16G16_FLOAT),
        format::R16F => plain(DXGI_FORMAT_R16_FLOAT),
        format::R32UINT => plain(DXGI_FORMAT_R32_UINT),
        format::BC7 => plain(DXGI_FORMAT_BC7_UNORM),
        format::BC5 => plain(DXGI_FORMAT_BC5_UNORM),
        format::RG32F => plain(DXGI_FORMAT_R32G32_FLOAT),
        format::RGBA8_SNORM => plain(DXGI_FORMAT_R8G8B8A8_SNORM),
        format::RGB10A2UNORM => plain(DXGI_FORMAT(24)), // DXGI_FORMAT_R10G10B10A2_UNORM
        format::RG11B10F => plain(DXGI_FORMAT(26)),     // DXGI_FORMAT_R11G11B10_FLOAT
        format::R32SINT => plain(DXGI_FORMAT_R32_SINT),
        format::RGBA32UINT => plain(DXGI_FORMAT_R32G32B32A32_UINT),
        format::RGBA32SINT => plain(DXGI_FORMAT_R32G32B32A32_SINT),
        format::R8_SNORM => plain(DXGI_FORMAT(63)),     // DXGI_FORMAT_R8_SNORM
        format::R8_UINT => plain(DXGI_FORMAT(62)),      // DXGI_FORMAT_R8_UINT
        format::R8_SINT => plain(DXGI_FORMAT(64)),      // DXGI_FORMAT_R8_SINT
        format::RG8_SNORM => plain(DXGI_FORMAT(51)),    // DXGI_FORMAT_R8G8_SNORM
        format::RG8_UINT => plain(DXGI_FORMAT(50)),     // DXGI_FORMAT_R8G8_UINT
        format::RG8_SINT => plain(DXGI_FORMAT(52)),     // DXGI_FORMAT_R8G8_SINT
        format::R16_UINT => plain(DXGI_FORMAT(57)),     // DXGI_FORMAT_R16_UINT
        format::R16_SINT => plain(DXGI_FORMAT(59)),     // DXGI_FORMAT_R16_SINT
        format::RG16_UINT => plain(DXGI_FORMAT(36)),    // DXGI_FORMAT_R16G16_UINT
        format::RG16_SINT => plain(DXGI_FORMAT(38)),    // DXGI_FORMAT_R16G16_SINT
        format::RGBA8_UINT => plain(DXGI_FORMAT(30)),   // DXGI_FORMAT_R8G8B8A8_UINT
        format::RGBA8_SINT => plain(DXGI_FORMAT(32)),   // DXGI_FORMAT_R8G8B8A8_SINT
        format::RGBA16_UINT => plain(DXGI_FORMAT(12)),  // DXGI_FORMAT_R16G16B16A16_UINT
        format::RGBA16_SINT => plain(DXGI_FORMAT(14)),  // DXGI_FORMAT_R16G16B16A16_SINT
        format::RG32_UINT => plain(DXGI_FORMAT(17)),    // DXGI_FORMAT_R32G32_UINT
        format::RG32_SINT => plain(DXGI_FORMAT(18)),    // DXGI_FORMAT_R32G32_SINT
        format::RGB10A2_UINT => plain(DXGI_FORMAT(25)), // DXGI_FORMAT_R10G10B10A2_UINT
        format::RGB9E5_FLOAT => plain(DXGI_FORMAT(67)), // DXGI_FORMAT_R9G9B9E5_SHAREDEXP
        format::BGRA8_SRGB => plain(DXGI_FORMAT(91)),   // DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        // sampled and rendered by plane: R8 views are its luma, RG8 views its chroma
        format::NV12 => Some(Fmt { resource: DXGI_FORMAT_NV12, srv: DXGI_FORMAT_R8_UNORM, rtv: DXGI_FORMAT_R8_UNORM, dsv: DXGI_FORMAT_UNKNOWN }),
        format::DEPTH32F => Some(Fmt { resource: DXGI_FORMAT_R32_TYPELESS, srv: DXGI_FORMAT_R32_FLOAT, rtv: DXGI_FORMAT_UNKNOWN, dsv: DXGI_FORMAT_D32_FLOAT }),
        format::DEPTH24_STENCIL8 => Some(Fmt {
            resource: DXGI_FORMAT_R24G8_TYPELESS,
            srv: DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
            rtv: DXGI_FORMAT_UNKNOWN,
            dsv: DXGI_FORMAT_D24_UNORM_S8_UINT,
        }),
        format::DEPTH32F_STENCIL8 => Some(Fmt {
            resource: DXGI_FORMAT(19), // DXGI_FORMAT_R32G8X24_TYPELESS
            srv: DXGI_FORMAT(21),      // DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS
            rtv: DXGI_FORMAT_UNKNOWN,
            dsv: DXGI_FORMAT(20),      // DXGI_FORMAT_D32_FLOAT_S8X24_UINT
        }),
        format::DEPTH16 => Some(Fmt {
            resource: DXGI_FORMAT(53), // DXGI_FORMAT_R16_TYPELESS
            srv: DXGI_FORMAT(56),      // DXGI_FORMAT_R16_UNORM
            rtv: DXGI_FORMAT_UNKNOWN,
            dsv: DXGI_FORMAT(55),      // DXGI_FORMAT_D16_UNORM
        }),
        // ASTC has no D3D11 format
        _ => None,
    }
}

/// Fixed-function states, made once per device.
pub struct States {
    pub raster: [ID3D11RasterizerState; 3],
    /// No test; LessEqual with/without writes; Greater with/without writes.
    pub depth: [ID3D11DepthStencilState; 5],
    /// blend states by (per-attachment mode bits, operation): made on first use
    pub blend: Mutex<HashMap<u32, ID3D11BlendState>>,
    pub raster_ext: Mutex<HashMap<(u8, u8, i32, u32, u32, bool), ID3D11RasterizerState>>,
    pub depth_ext: Mutex<HashMap<(bool, bool, u8, bool, u8, u8, [u8; 4], [u8; 4]), ID3D11DepthStencilState>>,
    /// keyed by the colour write masks, blend enables, blend params and alpha to coverage
    pub blend_ext: Mutex<HashMap<([u8; MAX_COLOR_ATTACHMENTS], [u8; MAX_COLOR_ATTACHMENTS], [[u8; 6]; MAX_COLOR_ATTACHMENTS], bool), ID3D11BlendState>>,
}

pub struct Device {
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    /// D3D11.1: constant-buffer windows into the per-frame arena
    pub ctx1: ID3D11DeviceContext1,
    pub factory: IDXGIFactory2,
    pub adapter3: Option<IDXGIAdapter3>,
    pub adapter_name: String,
    /// how many better adapters gave no device, `usize::MAX` on Windows' software adapter
    pub rank: usize,
    pub states: States,
    /// bit per HAL format the device can sample
    pub formats: u64,
    /// bit per HAL format the device can render to
    pub renderable: u64,
    /// bit per HAL format the device blends
    pub blendable: u64,
    pub lost: AtomicBool,
    /// what the backend allocates for itself (arenas, staging, leases, window copies), on the
    /// HAL's ledger as backend rows: one for the process, as the device counter counts it (every
    /// device of it: the HAL's, a replaced one's leftovers, the shared-texture copier's)
    pub pools: Arc<crate::ledger::Pools>,
}

/// [`open_flags::SYSTEM_GPU`]. For every device of the process, as they share textures.
pub static SYSTEM_GPU: AtomicBool = AtomicBool::new(false);

fn process_pools() -> Arc<crate::ledger::Pools> {
    static POOLS: std::sync::OnceLock<Arc<crate::ledger::Pools>> = std::sync::OnceLock::new();
    POOLS.get_or_init(Default::default).clone()
}

impl Device {
    /// On the best adapter that gives a device, but never on a lesser one than `lost`, the device
    /// it replaces, was on: while a GPU's driver restarts, that may be the only one there.
    pub fn new(lost: Option<&Device>) -> Result<Arc<Device>, String> {
        // SAFETY: COM calls on objects this function creates, each checked before its next use
        unsafe {
            let factory = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0), &IDXGIFactory2::IID)
                .and_then(|raw| IDXGIFactory2::from_raw(raw))
                .map_err(|e| hr("CreateDXGIFactory2", e))?;
            // the GPU with the most memory of its own (with a discrete GPU next to an iGPU the
            // discrete one renders, the iGPU only scans out; DWM moves the frames across);
            // adapter 0 (the primary output's) when none says more. The software adapter last.
            let system_gpu = SYSTEM_GPU.load(Ordering::Acquire);
            let mut adapters: Vec<_> = (0..).map_while(|i| factory.EnumAdapters(i).ok()).map(|a| {
                // (`system_gpu`: all GPUs count the same, so they stay in the system's order)
                let gpu_memory = a.GetDesc().ok().filter(|d| d.VendorId != 0x1414).map(|d| if system_gpu { 0 } else { d.DedicatedVideoMemory });
                (gpu_memory, a)
            }).collect();
            adapters.sort_by_key(|(gpu_memory, _)| std::cmp::Reverse(*gpu_memory));
            for (i, (gpu_memory, adapter)) in adapters.iter().enumerate() {
                let rank = if gpu_memory.is_some() { i } else { usize::MAX };
                if lost.is_some_and(|lost| rank > lost.rank) {
                    break;
                }
                // without video support where the driver refuses it (Windows' own software driver
                // on many virtual machines, or a GPU's from before Windows 8)
                for video_support in [true, false] {
                    match Device::create(&factory, adapter, rank, video_support) {
                        Ok(dev) => return Ok(dev),
                        Err(e) => eprintln!("[hal-d3d11] {e}"),
                    }
                }
            }
            Err("no adapter gives a device".into())
        }
    }

    fn create(factory: &IDXGIFactory2, adapter: &IDXGIAdapter, rank: usize, video_support: bool) -> Result<Arc<Device>, String> {
        // SAFETY: COM calls on live objects, each checked before its next use
        unsafe {
            let adapter_name = adapter
                .GetDesc()
                .map(|d| {
                    let len = d.Description.iter().position(|c| *c == 0).unwrap_or(d.Description.len());
                    String::from_utf16_lossy(&d.Description[..len])
                })
                .unwrap_or_default();
            let mut device: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                Some(adapter),
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_FLAG(D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 | if video_support { D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 } else { 0 }),
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .map_err(|e| hr(&format!("D3D11CreateDevice on \"{adapter_name}\" (feature level 11, video support {video_support})"), e))?;
            let device = device.ok_or("D3D11CreateDevice returned no device")?;
            let ctx = ctx.ok_or("D3D11CreateDevice returned no context")?;
            let ctx1 = ID3D11DeviceContext1::query(ctx.as_raw()).map_err(|e| hr("ID3D11DeviceContext1 (D3D11.1 runtime)", e))?;
            if let Ok(mt) = ID3D11Multithread::query(ctx.as_raw()) {
                let _ = mt.SetMultithreadProtected(true);
            }
            let adapter3 = IDXGIAdapter3::query(adapter.as_raw()).ok();

            let raster = |cull| -> Result<ID3D11RasterizerState, String> {
                let desc = D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: cull,
                    FrontCounterClockwise: b(true),
                    DepthClipEnable: b(true),
                    ScissorEnable: b(true),
                    ..Default::default()
                };
                let mut out = None;
                device.CreateRasterizerState(&desc, Some(&mut out)).map_err(|e| hr("CreateRasterizerState", e))?;
                out.ok_or_else(|| "CreateRasterizerState returned nothing".into())
            };
            let depth = |enable: bool, write, compare| -> Result<ID3D11DepthStencilState, String> {
                let op = D3D11_DEPTH_STENCILOP_DESC {
                    StencilFailOp: D3D11_STENCIL_OP_KEEP,
                    StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
                    StencilPassOp: D3D11_STENCIL_OP_KEEP,
                    StencilFunc: D3D11_COMPARISON_ALWAYS,
                };
                let desc = D3D11_DEPTH_STENCIL_DESC {
                    DepthEnable: b(enable),
                    DepthWriteMask: write,
                    DepthFunc: compare,
                    StencilEnable: b(false),
                    StencilReadMask: 0xff,
                    StencilWriteMask: 0xff,
                    FrontFace: op,
                    BackFace: op,
                };
                let mut out = None;
                device.CreateDepthStencilState(&desc, Some(&mut out)).map_err(|e| hr("CreateDepthStencilState", e))?;
                out.ok_or_else(|| "CreateDepthStencilState returned nothing".into())
            };
            let states = States {
                raster: [raster(D3D11_CULL_NONE)?, raster(D3D11_CULL_BACK)?, raster(D3D11_CULL_FRONT)?],
                depth: [
                    depth(false, D3D11_DEPTH_WRITE_MASK_ZERO, D3D11_COMPARISON_LESS_EQUAL)?,
                    depth(true, D3D11_DEPTH_WRITE_MASK_ALL, D3D11_COMPARISON_LESS_EQUAL)?,
                    depth(true, D3D11_DEPTH_WRITE_MASK_ZERO, D3D11_COMPARISON_LESS_EQUAL)?,
                    depth(true, D3D11_DEPTH_WRITE_MASK_ALL, D3D11_COMPARISON_GREATER)?,
                    depth(true, D3D11_DEPTH_WRITE_MASK_ZERO, D3D11_COMPARISON_GREATER)?,
                ],
                blend: Mutex::new(HashMap::new()),
                raster_ext: Mutex::new(HashMap::new()),
                depth_ext: Mutex::new(HashMap::new()),
                blend_ext: Mutex::new(HashMap::new()),
            };

            let (mut formats, mut renderable, mut blendable) = (0u64, 0u64, 0u64);
            for f in format::all() {
                let Some(fmt) = dxgi(f) else { continue };
                // a format counts only as far as the device reports it: sampled, or (depth and
                // integer texels, read unfiltered) a 2D texture of it
                let Ok(support) = device.CheckFormatSupport(fmt.resource) else { continue };
                let srv = if fmt.srv == fmt.resource { support } else { device.CheckFormatSupport(fmt.srv).unwrap_or(0) };
                if srv & D3D11_FORMAT_SUPPORT_SHADER_SAMPLE.0 as u32 != 0
                    || ((format::is_depth(f) || format::is_integer(f)) && srv & D3D11_FORMAT_SUPPORT_TEXTURE2D.0 as u32 != 0) {
                    formats |= 1 << f;
                }
                let target = if format::is_depth(f) { device.CheckFormatSupport(fmt.dsv).unwrap_or(0) & D3D11_FORMAT_SUPPORT_DEPTH_STENCIL.0 as u32 }
                    else { support & D3D11_FORMAT_SUPPORT_RENDER_TARGET.0 as u32 };
                if target != 0 {
                    renderable |= 1 << f;
                }
                if support & D3D11_FORMAT_SUPPORT_BLENDABLE.0 as u32 != 0 {
                    blendable |= 1 << f;
                }
            }
            Ok(Arc::new(Device {
                device,
                ctx,
                ctx1,
                factory: factory.clone(),
                adapter3,
                adapter_name,
                rank,
                states,
                formats,
                renderable,
                blendable,
                lost: AtomicBool::new(false),
                pools: process_pools(),
            }))
        }
    }

    /// The driver's budget and use of local video memory, when DXGI 1.4 reports it.
    pub fn budget(&self) -> Option<(u64, u64)> {
        let a = self.adapter3.as_ref()?;
        let info = unsafe { a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL) }.ok()?;
        Some((info.Budget, info.CurrentUsage))
    }

    /// The device's own count of this process's video memory (local plus non-local), when
    /// DXGI 1.4 reports it: what the ledger is checked against.
    pub fn usage(&self) -> Option<u64> {
        let a = self.adapter3.as_ref()?;
        let local = unsafe { a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL) }.ok()?;
        let non_local = unsafe { a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL) }.ok()?;
        Some(local.CurrentUsage + non_local.CurrentUsage)
    }

    /// Whether the device was removed or reset (asked of the device itself).
    pub fn check_lost(&self) -> bool {
        if self.lost.load(Ordering::Acquire) {
            return true;
        }
        let reason = unsafe { (self.device.vtable().GetDeviceRemovedReason)(self.device.as_raw()) };
        if reason.is_err() {
            if !self.lost.swap(true, Ordering::AcqRel) {
                eprintln!("[hal-d3d11] DEVICE LOST: GetDeviceRemovedReason {reason}");
            }
            return true;
        }
        false
    }

    /// The blend state of a draw: bit `2i` of `modes` enables blending on attachment `i`,
    /// bit `2i+1` writes it at all (an output the shader does not write keeps its pixels).
    pub fn blend_state(&self, modes: u32, max: bool, add: bool) -> Option<ID3D11BlendState> {
        let key = modes | (max as u32) << 31 | (add as u32) << 30;
        let mut cache = lock(&self.states.blend);
        if let Some(b) = cache.get(&key) {
            return Some(b.clone());
        }
        let mut desc = D3D11_BLEND_DESC { AlphaToCoverageEnable: b(false), IndependentBlendEnable: b(true), ..Default::default() };
        let op = if max { D3D11_BLEND_OP_MAX } else { D3D11_BLEND_OP_ADD };
        let dest = if max || add { D3D11_BLEND_ONE } else { D3D11_BLEND_INV_SRC_ALPHA };
        for (i, rt) in desc.RenderTarget.iter_mut().enumerate() {
            let blend = modes & (1 << (2 * i)) != 0;
            let write = modes & (1 << (2 * i + 1)) != 0;
            *rt = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: b(blend),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: dest,
                BlendOp: op,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: dest,
                BlendOpAlpha: op,
                RenderTargetWriteMask: if write { D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8 } else { 0 },
            };
        }
        let mut out = None;
        if let Err(e) = unsafe { self.device.CreateBlendState(&desc, Some(&mut out)) } {
            eprintln!("[hal-d3d11] CreateBlendState: {e}");
            return None;
        }
        let out = out?;
        cache.insert(key, out.clone());
        Some(out)
    }

    pub fn raster_state_ext(&self, rs: &RenderStateDesc, wireframe: bool) -> Option<ID3D11RasterizerState> {
        let key = (rs.cull, rs.front_face, rs.depth_bias, rs.depth_bias_slope_bits, rs.depth_bias_clamp_bits, wireframe);
        let mut cache = lock(&self.states.raster_ext);
        if let Some(r) = cache.get(&key) { return Some(r.clone()); }
        let cull = match rs.cull { 1 => D3D11_CULL_FRONT, 2 => D3D11_CULL_BACK, _ => D3D11_CULL_NONE };
        let desc = D3D11_RASTERIZER_DESC {
            FillMode: if wireframe { D3D11_FILL_MODE(2) } else { D3D11_FILL_SOLID },
            CullMode: cull,
            FrontCounterClockwise: b(rs.front_face != 1),
            DepthBias: rs.depth_bias,
            DepthBiasClamp: f32::from_bits(rs.depth_bias_clamp_bits),
            SlopeScaledDepthBias: f32::from_bits(rs.depth_bias_slope_bits),
            DepthClipEnable: b(rs.state_flags & render_state_flags::UNCLIPPED_DEPTH == 0),
            ScissorEnable: b(true),
            ..Default::default()
        };
        let mut out = None;
        if unsafe { self.device.CreateRasterizerState(&desc, Some(&mut out)) }.is_err() { return None; }
        let out = out?;
        cache.insert(key, out.clone());
        Some(out)
    }

    pub fn depth_state_ext(&self, rs: &RenderStateDesc, has_depth: bool) -> Option<ID3D11DepthStencilState> {
        let d_test = has_depth && rs.state_flags & render_state_flags::DEPTH_TEST != 0;
        let d_write = has_depth && rs.state_flags & render_state_flags::DEPTH_WRITE != 0;
        let s_test = has_depth && rs.state_flags & render_state_flags::STENCIL_TEST != 0;
        let key = (d_test, d_write, rs.depth_compare, s_test, rs.stencil_read_mask, rs.stencil_write_mask, rs.stencil_front, rs.stencil_back);
        let mut cache = lock(&self.states.depth_ext);
        if let Some(d) = cache.get(&key) { return Some(d.clone()); }
        let cmp = |c: u8| D3D11_COMPARISON_FUNC((c.min(7) + 1) as i32);
        let sop = |o: u8| D3D11_STENCIL_OP(match o { 0 => 1, 1 => 2, 2 => 3, 3 => 6, 4 => 4, 5 => 5, 6 => 7, 7 => 8, _ => 1 });
        let face = |s: [u8; 4]| D3D11_DEPTH_STENCILOP_DESC {
            StencilFailOp: sop(s[1]),
            StencilDepthFailOp: sop(s[2]),
            StencilPassOp: sop(s[3]),
            StencilFunc: cmp(s[0]),
        };
        let desc = D3D11_DEPTH_STENCIL_DESC {
            DepthEnable: b(d_test),
            DepthWriteMask: if d_write { D3D11_DEPTH_WRITE_MASK_ALL } else { D3D11_DEPTH_WRITE_MASK_ZERO },
            DepthFunc: cmp(rs.depth_compare),
            StencilEnable: b(s_test),
            StencilReadMask: rs.stencil_read_mask,
            StencilWriteMask: rs.stencil_write_mask,
            FrontFace: face(rs.stencil_front),
            BackFace: face(rs.stencil_back),
        };
        let mut out = None;
        if unsafe { self.device.CreateDepthStencilState(&desc, Some(&mut out)) }.is_err() { return None; }
        let out = out?;
        cache.insert(key, out.clone());
        Some(out)
    }

    pub fn blend_state_ext(&self, rs: &RenderStateDesc) -> Option<ID3D11BlendState> {
        let key = (rs.color_write_mask, rs.blend_enable, rs.blend_params, rs.state_flags & render_state_flags::ALPHA_TO_COVERAGE != 0);
        let mut cache = lock(&self.states.blend_ext);
        if let Some(b) = cache.get(&key) { return Some(b.clone()); }
        let factor = |f: u8| D3D11_BLEND(match f {
            0 => 1, 1 => 2, 2 => 3, 3 => 4, 4 => 5, 5 => 6,
            6 => 9, 7 => 10, 8 => 7, 9 => 8, 10 => 11, 11 => 14, 12 => 15, _ => 2,
        });
        let bop = |o: u8| D3D11_BLEND_OP((o.min(4) + 1) as i32);
        let mut desc = D3D11_BLEND_DESC {
            AlphaToCoverageEnable: b(rs.state_flags & render_state_flags::ALPHA_TO_COVERAGE != 0),
            IndependentBlendEnable: b(true),
            ..Default::default()
        };
        for i in 0..MAX_COLOR_ATTACHMENTS {
            let [sc, dc, oc, sa, da, oa] = rs.blend_params[i];
            desc.RenderTarget[i] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: b(rs.blend_enable[i] != 0),
                SrcBlend: factor(sc),
                DestBlend: factor(dc),
                BlendOp: bop(oc),
                SrcBlendAlpha: factor(sa),
                DestBlendAlpha: factor(da),
                BlendOpAlpha: bop(oa),
                RenderTargetWriteMask: rs.color_write_mask[i] & 0x0f,
            };
        }
        let mut out = None;
        if unsafe { self.device.CreateBlendState(&desc, Some(&mut out)) }.is_err() { return None; }
        let out = out?;
        cache.insert(key, out.clone());
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::CompilePool;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A long compile holds up only the thread running it: the jobs queued behind it run on the
    /// other threads (a queue per thread, filled round robin, left every other job behind it).
    #[test]
    fn a_long_compile_holds_up_only_its_own_thread() {
        let pool = CompilePool::new("test-compile", 2).unwrap();
        let (release, released) = mpsc::channel::<()>();
        let (done, finished) = mpsc::channel::<usize>();
        // the long one runs until the jobs queued after it are done
        pool.push(0, move || { let _ = released.recv_timeout(Duration::from_secs(10)); });
        for i in 1..=4 {
            let done = done.clone();
            pool.push(i, move || { let _ = done.send(i); });
        }
        for _ in 0..4 {
            finished.recv_timeout(Duration::from_secs(10)).expect("a job queued behind the long compile waited for it");
        }
        let _ = release.send(());
    }

    /// A compile a frame draws runs before the ones queued ahead of it that no frame draws.
    #[test]
    fn a_wanted_compile_goes_ahead_of_the_queue() {
        let pool = CompilePool::new("test-compile", 1).unwrap();
        let (release, released) = mpsc::channel::<()>();
        let (done, finished) = mpsc::channel::<usize>();
        // the one thread is busy while the queue fills
        pool.push(0, move || { let _ = released.recv_timeout(Duration::from_secs(10)); });
        for key in 1..=3 {
            let done = done.clone();
            pool.push(key, move || { let _ = done.send(key); });
        }
        pool.hurry(3);
        let _ = release.send(());
        let order: Vec<usize> = (0..3).map(|_| finished.recv_timeout(Duration::from_secs(10)).expect("every job runs")).collect();
        assert_eq!(order, [3, 1, 2]);
    }
}
