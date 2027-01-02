#![forbid(unsafe_code)]

//! Canvas presentation and the opt-in WebGL 1/2 and WebGPU bindings.
//!
//! No 3D API runs unless `RuntimeConfig::web_gpu_policy` is not `Disabled` and the host gave a
//! `gpu_backend`. Under `PromptPerOrigin` an origin the user has not allowed gets `null` from
//! `getContext`, a `navigator.gpu` whose adapter is `null`, and the chrome hears
//! `PageEvent::Web3dBlocked` once per document and API. An allowed origin gets live contexts
//! (`PageEvent::Web3dActive`); taking the permission back loses them on the next turn
//! (`webglcontextlost`, `device.lost`) and the backend frees the origin's GPU memory.
//!
//! Every turn the dirty 3D canvases present one frame each as `ResourceOp::PutCanvasGpu`: a
//! shared GPU texture the renderer samples in place, or RGBA pixels where sharing is unavailable.
//! `canvas.toDataURL()` and `ctx2d.drawImage(webglCanvas)` read the canvas back.
use crate::js_host::{own, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::{ResourceOp, RuntimeEvent};
use makepad_js::error::JsResult;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId, PropFlags};
#[cfg(feature = "webgl")]
use makepad_js::vm::Vm;
use makepad_web_dom::NodeId;
use makepad_web_types::{self as wt, CanvasHandle, PageEvent, Web3dApi, WebGpuPolicy};
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::{cell::{Cell, RefCell}, rc::{Rc, Weak}};

#[cfg(feature = "webgl")]
use makepad_web_webgl::{WebGlContextEventNotice, WebGlContextId, WebGlHostState};
#[cfg(feature = "webgpu")]
use makepad_web_webgpu::{WebGpuHostState, WebGpuPolicyDecision, WebGpuPolicyHook};

/// What the policy, the origin's permission and the build allow one API in a document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    /// No 3D at all: `null`, no `navigator.gpu`, nothing told to the chrome.
    Hidden,
    /// Off for this origin until the user allows it: `null`, and the chrome shows its pill.
    Blocked,
    Allowed,
}

struct Canvas3d {
    api: Web3dApi,
    ctx: u64,
    obj: JsValue,
    handle: CanvasHandle,
    /// The canvas's `width` and `height` the drawing buffer was last sized for.
    size: (u32, u32),
}

type CanvasDevice = RefCell<Box<dyn wt::GpuDevice>>;

/// Traffic and residency of one 2D canvas since its bitmap was made or resized.
#[derive(Clone, Copy, Debug, Default)]
pub struct CanvasGpuStats {
    pub commits: u64,
    /// Pixels a CPU bitmap sent up at commits, and `putImageData` sent to a GPU bitmap.
    pub uploaded_pixels: u64,
    pub full_uploads: u64,
    pub last_upload: Option<[u32; 4]>,
    /// Ops the GPU ran on the bitmap.
    pub gpu_ops: u64,
    /// Pixels read back into CPU memory: `getImageData`, exports, sources, moves to the CPU.
    pub readback_pixels: u64,
    /// Moves of the bitmap from the GPU into CPU memory.
    pub to_cpu: u64,
    /// Moves of the bitmap from CPU memory onto the GPU.
    pub to_gpu: u64,
    /// Where the pixels live now, and the CPU memory they take.
    pub residency: crate::canvas2d::Residency,
    pub cpu_bytes: usize,
}

impl PageSession {
    pub fn canvas_gpu_stats(&self, node: NodeId) -> Option<CanvasGpuStats> {
        let s = self.host.canvases.get(&node)?;
        let gpu = s.gpu.as_ref()?;
        Some(CanvasGpuStats { residency: s.residency(), cpu_bytes: s.cpu_bytes(), ..gpu.stats.get() })
    }
}

#[test]
fn canvas2d_retained_gpu_texels_survive_swapchain_rotation() {
    use makepad_web_gpu_core::HalGpuBackend;
    use wt::GpuBackend;
    let backend = std::sync::Arc::new(HalGpuBackend::new());
    let config = crate::RuntimeConfig { gpu_backend: Some(backend.clone()), ..Default::default() };
    let mut page = PageSession::with_transport(wt::Size::new(100., 100.), config, makepad_web_net::MockTransport::default());
    let events = page.handle_command(wt::PageCommand::LoadHtml {
        base_url: "https://canvas.test/".into(),
        html: "<canvas id=c width=48 height=32></canvas><script>
            const ctx = document.getElementById('c').getContext('2d');
            ctx.fillStyle = 'red'; ctx.fillRect(7, 9, 2, 2);
            </script>".into(),
    }, &mut wt::FixedTextMeasurer);
    let node = page.dom().get_element_by_id(page.host.page.doc, "c").unwrap();
    assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Resource(
        ResourceOp::PutCanvasGpu { .. } | ResourceOp::PutCanvasRgba { .. }))));
    drop(events);
    let events = page.handle_command(wt::PageCommand::EvalJs { id: 1,
        source: "ctx.fillStyle = 'blue'; ctx.fillRect(40, 16, 1, 1)".into() }, &mut wt::FixedTextMeasurer);
    if backend.backend_name() == "hal-headless" {
        let rgba = events.iter().find_map(|e| match e {
            RuntimeEvent::Resource(ResourceOp::PutCanvasRgba { rgba, .. }) => Some(rgba),
            _ => None,
        }).expect("headless bitmap");
        let pixels = |x: usize, y: usize| &rgba[(y * 48 + x) * 4..][..4];
        assert_eq!(pixels(7, 9), [255, 0, 0, 255]);
        assert_eq!(pixels(40, 16), [0, 0, 255, 255]);
        assert_eq!(pixels(8, 8), [0; 4]);
    } else {
        // The device's texture holds every commit's ink, whichever ring slot presented it.
        let gpu = page.host.canvases[&node].gpu.as_ref().expect("a GPU surface");
        assert_eq!(gpu.readback([7, 9, 1, 1]).unwrap(), [255, 0, 0, 255]);
        assert_eq!(gpu.readback([40, 16, 1, 1]).unwrap(), [0, 0, 255, 255]);
        assert_eq!(gpu.readback([8, 8, 1, 1]).unwrap(), [0; 4]);
        let stats = page.canvas_gpu_stats(node).unwrap();
        assert_eq!((stats.uploaded_pixels, stats.commits), (5, 2));
    }
    drop(events);
    drop(page);
    assert_eq!(backend.stats_snapshot().total_vram_bytes, 0);
}

#[cfg(test)]
mod canvas_residency_tests {
    use super::*;
    use crate::canvas2d::Residency;
    use makepad_web_gpu_core::HalGpuBackend;

    /// A page with the host's GPU: canvases run on it where it runs 2D canvases and shares
    /// their frames, on the CPU where it does not (a headless node).
    fn page(html: &str) -> (PageSession, bool) {
        let backend = std::sync::Arc::new(HalGpuBackend::new());
        let gpu = backend.backend_name() != "hal-headless";
        let config = crate::RuntimeConfig { gpu_backend: Some(backend), ..Default::default() };
        let mut page = PageSession::with_transport(wt::Size::new(100., 100.), config, makepad_web_net::MockTransport::default());
        page.handle_command(wt::PageCommand::LoadHtml { base_url: "https://canvas.test/".into(), html: html.into() }, &mut wt::FixedTextMeasurer);
        (page, gpu)
    }

    fn js(page: &mut PageSession, source: &str) -> String {
        let events = page.handle_command(wt::PageCommand::EvalJs { id: 1, source: source.into() }, &mut wt::FixedTextMeasurer);
        let result = events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
            _ => None,
        });
        match result {
            Some((true, value)) => value,
            other => panic!("script failed: {other:?}\n{source}"),
        }
    }

    fn node(page: &PageSession, id: &str) -> NodeId { page.dom().get_element_by_id(page.host.page.doc, id).unwrap() }

    /// Every residency move keeps one copy of the pixels and draws the same ones: a large
    /// `drawImage` moves the bitmap onto the GPU, where `fillRect`, `clearRect`,
    /// `putImageData`, an overlapping self-copy and reads run in place, and a path brings
    /// it back with all of that ink.
    #[test]
    fn canvas2d_residency_moves_keep_one_copy_and_the_same_pixels() {
        let (mut page, gpu) = page("<canvas id=c width=48 height=32></canvas><canvas id=s width=300 height=300></canvas><script>
            const c = document.getElementById('c'), x = c.getContext('2d');
            const s = document.getElementById('s'), sx = s.getContext('2d');
            sx.fillStyle = 'red'; sx.fillRect(0, 0, 300, 300);
            const px = (X, Y) => Array.from(x.getImageData(X, Y, 1, 1).data).join(',');
            </script>");
        let c = node(&page, "c");
        let quota = page.host.canvas_bytes;
        let at = |page: &PageSession| { let s = &page.host.canvases[&c]; (s.residency(), s.cpu_bytes(), s.byte_len()) };
        assert_eq!(at(&page), (Residency::Empty, 0, 48 * 32 * 4));
        assert_eq!(js(&mut page, "px(3, 3)"), "0,0,0,0");
        assert_eq!(at(&page).0, Residency::Empty, "a read allocates nothing");
        let out = js(&mut page, "x.drawImage(s, 0, 0, 300, 300, 0, 0, 48, 32);
            const g = x.createImageData(1, 1); g.data.set([0, 255, 0, 255]); x.putImageData(g, 5, 5);
            x.clearRect(0, 0, 2, 2); x.fillStyle = 'blue'; x.fillRect(20, 20, 2, 2);
            x.drawImage(c, 18, 18, 6, 6, 21, 18, 6, 6);
            [px(10, 10), px(5, 5), px(0, 0), px(20, 20), px(23, 20), px(26, 23)].join('|')");
        assert_eq!(out, "255,0,0,255|0,255,0,255|0,0,0,0|0,0,255,255|0,0,255,255|255,0,0,255");
        let expected = if gpu { (Residency::Gpu, 0) } else { (Residency::Cpu, 48 * 32 * 4) };
        assert_eq!((at(&page).0, at(&page).1), expected, "reads leave the bitmap where it is");
        let out = js(&mut page, "x.beginPath(); x.rect(40, 0, 2, 2); x.fill();
            [px(10, 10), px(5, 5), px(0, 0), px(20, 20), px(23, 20), px(40, 0)].join('|')");
        assert_eq!(out, "255,0,0,255|0,255,0,255|0,0,0,0|0,0,255,255|0,0,255,255|0,0,255,255");
        assert_eq!(at(&page), (Residency::Cpu, 48 * 32 * 4, 48 * 32 * 4));
        if gpu {
            let stats = page.canvas_gpu_stats(c).unwrap();
            assert_eq!((stats.to_gpu, stats.to_cpu, stats.full_uploads), (0, 1, 0), "{stats:?}");
        }
        js(&mut page, "c.width = 48");
        assert_eq!(at(&page), (Residency::Empty, 0, 48 * 32 * 4));
        assert_eq!(page.host.canvas_bytes, quota, "the budget counts each bitmap once, wherever it lives");
    }

    /// A canvas drawn into another samples what it was at the call, whatever is drawn on it
    /// after, before the GPU runs the draw.
    #[test]
    fn canvas2d_draw_image_pins_the_source_at_the_call() {
        let (mut page, gpu) = page("<canvas id=a width=300 height=300></canvas><canvas id=b width=300 height=300></canvas><script>
            const a = document.getElementById('a').getContext('2d'), b = document.getElementById('b').getContext('2d');
            const big = document.createElement('canvas'); big.width = big.height = 300;
            big.getContext('2d').fillStyle = 'lime'; big.getContext('2d').fillRect(0, 0, 300, 300);
            a.drawImage(big, 0, 0);
            </script>");
        let out = js(&mut page, "b.drawImage(a.canvas, 0, 0); a.fillStyle = 'blue'; a.fillRect(0, 0, 300, 300);
            b.drawImage(a.canvas, 100, 100, 10, 10, 200, 200, 10, 10);
            [b.getImageData(5, 5, 1, 1).data, b.getImageData(205, 205, 1, 1).data, a.getImageData(5, 5, 1, 1).data]
                .map(d => Array.from(d).join(',')).join('|')");
        assert_eq!(out, "0,255,0,255|0,0,255,255|0,0,255,255");
        let (a, b) = (node(&page, "a"), node(&page, "b"));
        let expected = if gpu { Residency::Gpu } else { Residency::Cpu };
        assert_eq!((page.host.canvases[&a].residency(), page.host.canvases[&b].residency()), (expected, expected));
        if gpu {
            // The GPU canvas went into the other in place: no pixels of it were read back for it.
            assert_eq!(page.canvas_gpu_stats(a).unwrap().readback_pixels, 1);
        }
    }

    /// The taint belongs to the bitmap: it survives every residency move and a resize, and goes
    /// with what is made of the canvas (a pattern, an `ImageBitmap`, a drawing into another
    /// canvas, an `OffscreenCanvas`'s transferred bitmap). A tainted canvas exports nothing.
    #[test]
    fn canvas2d_taint_survives_residency_moves_and_travels_with_pictures() {
        let (mut page, _) = page("<canvas id=a width=300 height=300></canvas><script>
            const a = document.getElementById('a'), ax = a.getContext('2d');
            ax.fillStyle = 'red'; ax.fillRect(0, 0, 300, 300);
            const made = (w, h) => { const c = document.createElement('canvas'); c.width = w; c.height = h; return c.getContext('2d'); };
            const read = x => { try { x.getImageData(0, 0, 1, 1); return 'clean'; } catch (e) { return e.name; } };
            const out = [];
            </script>");
        let a = node(&page, "a");
        // A cross-origin picture drawn in clears the flag for good.
        page.host.canvases.get_mut(&a).unwrap().origin_clean = false;
        js(&mut page, "(async () => {
            const b = made(300, 300); b.filter = 'blur(1px)'; b.drawImage(a, 0, 0);
            out.push('drawn:' + read(b));
            b.beginPath(); b.arc(9, 9, 4, 0, 7); b.fill();
            out.push('path:' + read(b));
            b.canvas.width = 300; out.push('resized:' + read(b));
            const p = made(8, 8); p.fillStyle = p.createPattern(a, 'repeat'); p.fillRect(0, 0, 8, 8);
            out.push('pattern:' + read(p));
            const i = made(8, 8); i.drawImage(await createImageBitmap(a), 0, 0); out.push('bitmap:' + read(i));
            const o = new OffscreenCanvas(8, 8), ox = o.getContext('2d'); ox.drawImage(a, 0, 0);
            out.push('offscreen:' + read(ox));
            out.push('blob:' + await o.convertToBlob().then(() => 'ran', e => e.name));
            const t = made(8, 8); t.drawImage(o.transferToImageBitmap(), 0, 0);
            out.push('transferred:' + read(t) + ',' + read(ox));
            try { a.toDataURL(); out.push('url:ran'); } catch (e) { out.push('url:' + e.name); }
            out.push('own:' + read(ax) + ',clean:' + read(made(4, 4)));
        })()");
        page.poll_until_idle(&mut wt::FixedTextMeasurer, std::time::Duration::from_secs(2));
        assert_eq!(js(&mut page, "out.join('|')"), "drawn:SecurityError|path:SecurityError|resized:SecurityError|\
            pattern:SecurityError|bitmap:SecurityError|offscreen:SecurityError|blob:SecurityError|\
            transferred:SecurityError,clean|url:SecurityError|own:SecurityError,clean:clean");
    }

    /// A 2D canvas whose GPU bitmap is lost hears `contextlost`, and `contextrestored` unless
    /// the page cancels the first.
    #[test]
    fn canvas2d_context_loss_fires_lost_then_restored_unless_canceled() {
        let (mut page, _) = page("<canvas id=c width=8 height=8></canvas><canvas id=d width=8 height=8></canvas><script>
            const out = {c: [], d: []}, c = document.getElementById('c'), d = document.getElementById('d'), states = [];
            for (const k of ['contextlost', 'contextrestored']) {
                c.addEventListener(k, e => out.c.push(e.type));
                c.addEventListener(k, () => states.push(c.getContext('2d').isContextLost()));
                d.addEventListener(k, e => { out.d.push(e.type); e.preventDefault(); });
            }
            c.getContext('2d').fillRect(0, 0, 1, 1); d.getContext('2d').fillRect(0, 0, 1, 1);
            </script>");
        for id in ["c", "d"] {
            let s = page.host.canvases.get_mut(&node(&page, id)).unwrap();
            (s.context_loss, s.origin_clean) = (crate::canvas2d::ContextLoss::Pending, id == "d");
        }
        // The commit that finds the loss queues the events; the next turn delivers them.
        js(&mut page, "0");
        js(&mut page, "0");
        // Each canvas hears its own events in order; canvases go in no particular order.
        assert_eq!(js(&mut page, "out.c.join() + '|' + out.d.join()"), "contextlost,contextrestored|contextlost");
        assert_eq!(js(&mut page, "states.concat(d.getContext('2d').isContextLost()).join()"), "true,false,true");
        assert!(page.host.gpu3d.bitmaps.lost.is_empty());
        let clean = |id| page.host.canvases[&node(&page, id)].origin_clean;
        assert_eq!((clean("c"), clean("d")), (false, true), "a lost bitmap keeps the canvas's taint");
    }
}

/// Ops recorded for one canvas before they run as a batch, whatever the next commit.
const MAX_PENDING_OPS: usize = 1024;

/// A 2D canvas's surface on its origin's shared GPU device. While the canvas is GPU-resident
/// the device's texture is its bitmap; otherwise it holds the CPU bitmap as of the last
/// commit, so only new ink crosses to the GPU and ring rotation loses nothing. Ops wait here
/// and run in order, as one batch, before anything reads or presents the texture.
pub(crate) struct CanvasGpu {
    device: Rc<CanvasDevice>,
    surface: wt::GpuSurfaceId,
    size: (u32, u32),
    ops: RefCell<Vec<wt::GpuCanvas2dOp>>,
    stats: Cell<CanvasGpuStats>,
    /// The texture holds pixels a canvas starting over must clear first.
    written: Cell<bool>,
    /// The device failed a read or a batch: what it held is gone.
    failed: Cell<bool>,
}

impl Drop for CanvasGpu {
    fn drop(&mut self) {
        self.device.borrow_mut().destroy_canvas_surface(self.surface);
    }
}

impl CanvasGpu {
    fn new(device: Rc<CanvasDevice>, width: u32, height: u32, alpha: bool) -> Result<Self, wt::GpuError> {
        let surface = device.borrow_mut().create_canvas2d_surface(wt::CanvasSurfaceDesc {
            width, height, format: wt::GpuTextureFormat::Bgra8Unorm, alpha, depth: false, antialias: false,
            premultiplied_alpha: false, ..Default::default()
        })?;
        Ok(Self { device, surface, size: (width, height), ops: RefCell::default(), stats: Cell::default(), written: Cell::new(false),
            failed: Cell::new(false) })
    }

    fn checked<T>(&self, result: Result<T, wt::GpuError>) -> Result<T, wt::GpuError> {
        if result.is_err() { self.failed.set(true); }
        result
    }

    /// Whether the device failed this surface, taking the GPU bitmap with it.
    pub(crate) fn failed(&self) -> bool { self.failed.get() }

    fn bump(&self, f: impl FnOnce(&mut CanvasGpuStats)) {
        let mut stats = self.stats.get();
        f(&mut stats);
        self.stats.set(stats);
    }

    /// Whether `other` lives on the same device, so one canvas can sample the other in place.
    pub(crate) fn same_device(&self, other: &CanvasGpu) -> bool { Rc::ptr_eq(&self.device, &other.device) }

    pub(crate) fn surface(&self) -> wt::GpuSurfaceId { self.surface }

    pub(crate) fn note_move(&self, to_gpu: bool) {
        self.bump(|s| if to_gpu { s.to_gpu += 1 } else { s.to_cpu += 1 });
    }

    /// Queues one op; a long run of ops goes to the GPU without waiting for a commit.
    pub(crate) fn record(&self, op: wt::GpuCanvas2dOp) -> Result<(), wt::GpuError> {
        self.written.set(true);
        let full = {
            let mut ops = self.ops.borrow_mut();
            ops.push(op);
            ops.len() >= MAX_PENDING_OPS
        };
        if full { self.flush() } else { Ok(()) }
    }

    /// Whether the texture holds pixels of an earlier bitmap.
    pub(crate) fn written(&self) -> bool { self.written.get() }

    /// Clears the whole texture: transparent, or opaque black without alpha.
    pub(crate) fn clear(&self) -> Result<(), wt::GpuError> {
        let (width, height) = self.size;
        let draw = wt::GpuCanvas2dDraw { composite: wt::GpuCompositeOp::Clear, ..Default::default() };
        self.record(wt::GpuCanvas2dOp::FillRect { rect: [0., 0., width as f32, height as f32], color: [0.; 4], draw })
    }

    /// Drops the queued ops: the bitmap they drew on was cleared.
    pub(crate) fn discard(&self) { self.ops.borrow_mut().clear(); }

    /// Runs the queued ops in order.
    pub(crate) fn flush(&self) -> Result<(), wt::GpuError> {
        let ops = std::mem::take(&mut *self.ops.borrow_mut());
        if ops.is_empty() { return Ok(()); }
        self.bump(|s| s.gpu_ops += ops.len() as u64);
        let result = self.device.borrow_mut().canvas2d_execute(self.surface, &ops);
        self.checked(result)
    }

    /// Straight-alpha RGBA8 rows of `[x, y, w, h]` of the texture, after the queued ops: an
    /// authorized read by the canvas's own runtime, which keeps the taint with the bitmap.
    pub(crate) fn readback(&self, rect: [u32; 4]) -> Result<Vec<u8>, wt::GpuError> {
        self.flush()?;
        let result = self.device.borrow_mut().readback_texture(wt::ReadbackTarget::Canvas(self.surface), rect);
        let pixels = self.checked(result)?;
        self.bump(|s| s.readback_pixels += u64::from(rect[2]) * u64::from(rect[3]));
        Ok(pixels)
    }

    /// Replaces `[x, y, w, h]` of the texture with straight-alpha sRGB rows.
    pub(crate) fn upload(&self, rect: [u32; 4], rgba: Vec<u8>) -> Result<(), wt::GpuError> {
        let full = (rect[2], rect[3]) == self.size;
        self.bump(|s| {
            s.uploaded_pixels += u64::from(rect[2]) * u64::from(rect[3]);
            s.full_uploads += u64::from(full);
            s.last_upload = Some(rect);
        });
        self.record(wt::GpuCanvas2dOp::PutPixels { rect, rgba8: std::sync::Arc::new(rgba) })
    }

    pub(crate) fn draw_video(&self, video: &wt::gpu::GpuCanvas2dVideo<'_>) -> Result<bool, wt::GpuError> {
        self.flush()?;
        let result = self.device.borrow_mut().canvas2d_video(self.surface, video);
        if self.checked(result)? {
            self.written.set(true);
            self.bump(|s| s.gpu_ops += 1);
            return Ok(true);
        }
        Ok(false)
    }

    /// Draws straight-alpha sRGB pixels of a picture: they go up as a texture of the device for
    /// this one op, which runs now and so reads them as they were at the call.
    pub(crate) fn draw_pixels(&self, (width, height): (u32, u32), rgba: &[u8], op: impl FnOnce(wt::GpuCanvas2dSource) -> wt::GpuCanvas2dOp)
        -> Result<(), wt::GpuError> {
        let texture = {
            let mut gpu = self.device.borrow_mut();
            let texture = gpu.create_texture(wt::GpuTextureDesc {
                width, height, format: wt::GpuTextureFormat::Rgba8Unorm,
                usage: wt::GpuTextureUsage::TEXTURE_BINDING.union(wt::GpuTextureUsage::COPY_DST), ..Default::default()
            })?;
            let written = gpu.write_texture(wt::GpuTextureWriteDst { texture, mip_level: 0, origin: [0; 3], aspect: wt::GpuTextureAspect::All },
                rgba, wt::GpuTexDataLayout { width, height, bytes_per_row: Some(width * 4), rows_per_image: Some(height),
                    depth_or_array_layers: 1, offset: 0, flip_y: false, premultiply_alpha: false });
            if let Err(error) = written { gpu.destroy_texture(texture); return Err(error); }
            texture
        };
        let result = self.record(op(wt::GpuCanvas2dSource::Texture(texture))).and_then(|()| self.flush());
        // Destroying it waits on the queue for the draw that samples it.
        self.device.borrow_mut().destroy_texture(texture);
        result
    }

    pub(crate) fn present(&self) -> Result<wt::GpuCanvasSurface, wt::GpuError> {
        self.flush()?;
        let surface = self.device.borrow_mut().present_canvas(self.surface)?;
        self.bump(|s| s.commits += 1);
        Ok(surface)
    }
}

/// One device per origin, shared by its 2D canvases: a context per element could otherwise
/// evict the page's own WebGL or WebGPU contexts.
#[derive(Default)]
struct CanvasDevices {
    devices: HashMap<String, Weak<CanvasDevice>>,
    /// The backend presents no shared GPU frames (or runs no 2D canvas): canvases stay on the
    /// CPU and go out as pixels.
    no_sharing: bool,
    /// 2D canvases whose GPU bitmap went with a lost device: `contextlost` is due at them.
    lost: Vec<NodeId>,
}

/// Gives 2D canvas `n` a surface on its origin's shared GPU device, sized as its bitmap.
/// `false` when the host has no GPU that runs 2D canvases and shares their frames: the
/// canvas then lives on the CPU and goes out as pixels.
pub(crate) fn attach_canvas_gpu(h: &mut WebHost, n: NodeId) -> bool {
    let Some(s) = h.canvases.get(&n) else { return false };
    let (width, height, alpha) = (s.width, s.height, s.attributes.alpha);
    if s.gpu.as_ref().is_some_and(|g| g.size == (width, height)) { return true; }
    if width == 0 || height == 0 || h.config.embedded_document || h.gpu3d.bitmaps.no_sharing { return false; }
    let Some(backend) = h.config.gpu_backend.clone() else { return false };
    let origin = h.document_origin(h.owner_document(n)).to_string();
    let device = match h.gpu3d.bitmaps.devices.get(&origin).and_then(Weak::upgrade) {
        Some(device) => device,
        None => {
            let gpu = match backend.create_device(&origin, Web3dApi::WebGpu) {
                Ok(gpu) => gpu,
                Err(error) => { h.console(2, format!("Canvas2D GPU device unavailable: {error}")); return false; }
            };
            if !gpu.supports_canvas2d() {
                h.gpu3d.bitmaps.no_sharing = true;
                return false;
            }
            let device = Rc::new(RefCell::new(gpu));
            h.gpu3d.bitmaps.devices.retain(|_, d| d.strong_count() > 0);
            h.gpu3d.bitmaps.devices.insert(origin, Rc::downgrade(&device));
            device
        }
    };
    let gpu = match CanvasGpu::new(device, width, height, alpha) {
        Ok(gpu) => gpu,
        Err(error) => { h.console(2, format!("Canvas2D GPU surface unavailable: {error}")); return false; }
    };
    let Some(s) = h.canvases.get_mut(&n) else { return false };
    // A new surface is cleared: the next commit sends it all of a bitmap drawn before it.
    s.gpu = Some(gpu);
    true
}

/// Pins GPU canvas `n` for the `drawImage` onto canvas `into` about to run, when both live on
/// one device and `into` draws it there. `n`'s queued ops run now, so the draw samples it as
/// it is at the call, however `n` changes before the GPU gets to the draw.
pub(crate) fn pin_gpu_canvas(h: &mut WebHost, n: NodeId, into: NodeId, clean: bool) -> bool {
    if h.canvases.get(&n).is_none_or(|s| s.residency() != crate::canvas2d::Residency::Gpu) { return false; }
    if h.canvases.get(&into).is_none_or(|d| !d.wants_gpu_image(f32::INFINITY)) || !attach_canvas_gpu(h, into) { return false; }
    let (Some(src), Some(dst)) = (h.canvases.get(&n), h.canvases.get(&into)) else { return false };
    let (Some(from), Some(to)) = (&src.gpu, &dst.gpu) else { return false };
    if !dst.takes_gpu_image() || !from.same_device(to) || (n != into && from.flush().is_err()) { return false; }
    let surface = from.surface();
    let Some(dst) = h.canvases.get_mut(&into) else { return false };
    dst.gpu_image = Some(crate::canvas2d::GpuImage::Canvas { surface, clean });
    true
}

/// Gives canvas `into` its GPU surface ahead of a `drawImage` of `pixels` source pixels that
/// is worth running there (a filter, a shadow, a large picture).
pub(crate) fn prepare_gpu_image(h: &mut WebHost, into: NodeId, pixels: f32) {
    if h.canvases.get(&into).is_some_and(|d| d.gpu.is_none() && d.wants_gpu_image(pixels)) { attach_canvas_gpu(h, into); }
}

/// Returns `None` on backpressure. In that case the caller retains all writes.
pub(crate) fn canvas_commit(h: &mut WebHost, node: NodeId) -> Option<ResourceOp> {
    let op = commit_bitmap(h, node);
    if let Some(s) = h.canvases.get_mut(&node).filter(|s| s.context_loss == crate::canvas2d::ContextLoss::Pending) {
        s.context_loss = crate::canvas2d::ContextLoss::Reported;
        if !h.gpu3d.bitmaps.lost.contains(&node) { h.gpu3d.bitmaps.lost.push(node); }
    }
    op
}

fn commit_bitmap(h: &mut WebHost, node: NodeId) -> Option<ResourceOp> {
    let s = h.canvases.get_mut(&node)?;
    let (handle, width, height) = (s.handle, s.width, s.height);
    if s.gpu.as_ref().is_some_and(CanvasGpu::failed) { s.lose_gpu(); }
    if width == 0 || height == 0 {
        s.gpu = None;
        return Some(ResourceOp::RemoveCanvas { handle });
    }
    // A bitmap with nothing drawn shows through: no pixel memory anywhere stands for it.
    if s.is_empty() && s.attributes.alpha { return Some(ResourceOp::RemoveCanvas { handle }); }
    if attach_canvas_gpu(h, node) {
        let s = h.canvases.get_mut(&node)?;
        match s.present_gpu() {
            Ok(surface) if matches!(surface.backing, wt::GpuCanvasBacking::SharedNative { .. }) && surface.lease.is_some() => {
                return Some(ResourceOp::PutCanvasGpu { handle, surface });
            }
            // Without native sharing every turn would read the whole canvas back: the bitmap
            // comes down once and the canvases of this document go out as pixels.
            Ok(_) => {
                h.gpu3d.bitmaps.no_sharing = true;
                for s in h.canvases.values_mut() { s.leave_gpu(); }
            }
            Err(wt::GpuError::QuotaExceeded(reason)) if reason == "canvas swapchain busy" => return None,
            Err(wt::GpuError::ContextLost(_)) => s.lose_gpu(),
            Err(error) => {
                s.leave_gpu();
                h.events_out.push(RuntimeEvent::Page(PageEvent::Console {
                    level: 2, message: format!("Canvas2D GPU presentation unavailable: {error}"),
                }));
            }
        }
    }
    let s = h.canvases.get(&node)?;
    if s.is_empty() && s.attributes.alpha { return Some(ResourceOp::RemoveCanvas { handle }); }
    Some(ResourceOp::PutCanvasRgba { handle, width, height, rgba: s.srgb8().into_owned() })
}

/// A DOM picture handed to `texImage2D` / `copyExternalImageToTexture`, resolved with the
/// document in reach just before the call, for the provider that only sees the JS heap.
#[cfg(any(feature = "webgl", feature = "webgpu"))]
struct Staged {
    /// The wrapper object being uploaded.
    obj: ObjId,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    /// The same pixels as decoded, when the picture's file holds sixteen bits per component.
    #[cfg(feature = "webgl")]
    rgba16: Option<Vec<u16>>,
    origin_clean: bool,
}

#[cfg(any(feature = "webgl", feature = "webgpu"))]
type Stage = Rc<RefCell<Option<Staged>>>;

#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn take_staged(stage: &Stage, val: JsValue) -> Option<Staged> {
    let mut st = stage.borrow_mut();
    if st.as_ref().map(|s| s.obj) != Some(val.as_obj()?) { return None; }
    st.take()
}

/// The per-document 3D state of a [`WebHost`].
#[derive(Default)]
pub(crate) struct Gpu3d {
    canvases: HashMap<NodeId, Canvas3d>,
    bitmaps: CanvasDevices,
    pub(crate) offscreen: crate::offscreen_js::Placeholders,
    /// `(active, api, origin)` the chrome was already told about in this document.
    noticed: Vec<(bool, Web3dApi, String)>,
    revoked: bool,
    /// The originals of the texture upload methods wrapped to stage DOM pictures.
    originals: Vec<ObjId>,
    #[cfg(feature = "webgl")]
    gl_wrapped: bool,
    #[cfg(any(feature = "webgl", feature = "webgpu"))]
    stage: Stage,
    #[cfg(feature = "webgl")]
    webgl: Option<WebGlHostState>,
    #[cfg(feature = "webgpu")]
    webgpu: Option<WebGpuHostState>,
    #[cfg(feature = "webgpu")]
    gpu_active: Rc<std::cell::Cell<bool>>,
}

impl Gpu3d {
    /// `HostTraceHook::host_extension_mut`: the WebGL and WebGPU crates find their state here.
    pub(crate) fn extension(&mut self, t: TypeId) -> Option<&mut dyn Any> {
        #[cfg(feature = "webgl")]
        if t == TypeId::of::<WebGlHostState>() {
            return self.webgl.as_mut().map(|s| s as &mut dyn Any);
        }
        #[cfg(feature = "webgpu")]
        if t == TypeId::of::<WebGpuHostState>() {
            return self.webgpu.as_mut().map(|s| s as &mut dyn Any);
        }
        let _ = t;
        None
    }

    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        for c in self.canvases.values() { tr.mark_value(c.obj); }
        for &f in &self.originals { tr.mark_obj(f); }
        #[cfg(feature = "webgl")]
        if let Some(s) = &mut self.webgl { s.mark_roots(tr); }
        #[cfg(feature = "webgpu")]
        if let Some(s) = &mut self.webgpu { s.mark_roots(tr); }
    }

    pub(crate) fn trace_object(&mut self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        #[cfg(feature = "webgl")]
        if let Some(s) = self.webgl.as_mut().filter(|s| s.owns_class(class)) { return s.trace_object(class, id, tr); }
        #[cfg(feature = "webgpu")]
        if let Some(s) = &mut self.webgpu { s.trace_object(class, id, tr); }
        let _ = (class, id, tr);
    }

    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        #[cfg(feature = "webgl")]
        if let Some(s) = self.webgl.as_mut().filter(|s| s.owns_class(class)) { return s.finalize_object(class, id); }
        #[cfg(feature = "webgpu")]
        if let Some(s) = &mut self.webgpu { s.finalize_object(class, id); }
        let _ = (class, id);
    }

    /// The canvas has a WebGL or WebGPU context (so `getContext("2d")` gives `null`).
    pub(crate) fn has_context(&self, n: NodeId) -> bool { self.canvases.contains_key(&n) }

    /// Every WebGL context belongs to a canvas; a WebGPU device may draw to none.
    fn in_use(&self) -> bool {
        #[cfg(feature = "webgpu")]
        if self.webgpu.is_some() { return true; }
        !self.canvases.is_empty()
    }

    fn node_of(&self, api: Web3dApi, ctx: u64) -> Option<(NodeId, CanvasHandle)> {
        let gl = |a: Web3dApi| a != Web3dApi::WebGpu;
        self.canvases.iter().find(|(_, c)| c.ctx == ctx && gl(c.api) == gl(api)).map(|(&n, c)| (n, c.handle))
    }
}

fn compiled(api: Web3dApi) -> bool {
    match api {
        Web3dApi::WebGl1 | Web3dApi::WebGl2 => cfg!(feature = "webgl"),
        Web3dApi::WebGpu => cfg!(feature = "webgpu"),
    }
}

fn secure_context(h: &WebHost) -> bool {
    makepad_web_net::is_potentially_trustworthy(&h.page.url) || h.page.is_file
}

/// Whether `doc` is a secure context: the page is, and so is every frame's own URL on the way
/// up to it (an `about:` document takes its parent's).
fn doc_secure(h: &WebHost, mut doc: NodeId) -> bool {
    if !secure_context(h) { return false; }
    for _ in 0..=crate::frames::MAX_IFRAME_DEPTH + 1 {
        if doc == h.page.doc { return true; }
        let url = h.document_url(doc);
        if !(makepad_web_net::is_potentially_trustworthy(&url) || url.scheme() == "about"
            || (url.scheme() == "file" && h.page.is_file)) { return false; }
        // A document in no frame (one script created) has no ancestors to ask.
        let Some(&iframe) = h.frames.by_doc.get(&doc) else { return true };
        doc = h.page.dom.composed_root(iframe);
    }
    false
}

pub(crate) fn gate(h: &WebHost, api: Web3dApi) -> Gate {
    gate_for(h, api, h.page.doc)
}

/// The gate of `api` for a canvas of `doc`: a frame's origin and secure context decide its own.
fn gate_for(h: &WebHost, api: Web3dApi, doc: NodeId) -> Gate {
    let c = &h.config;
    if c.web_gpu_policy == WebGpuPolicy::Disabled || c.gpu_backend.is_none() || !compiled(api) { return Gate::Hidden; }
    let secure = doc_secure(h, doc);
    if api == Web3dApi::WebGpu && !secure { return Gate::Hidden; }
    let allowed = c.web_gpu_policy == WebGpuPolicy::AllowAll || c.web_3d_permissions.as_ref()
        .is_some_and(|p| p.is_allowed(c.web_gpu_policy, &h.document_origin(doc).to_string(), secure, api));
    if allowed { Gate::Allowed }
    else if api == Web3dApi::WebGpu && c.wire_profile == crate::WireProfile::SafariMacOs { Gate::Hidden }
    else { Gate::Blocked }
}

/// Tells the chrome once per document, API and origin that 3D was blocked or went live, with
/// the origin of the document `doc` that asked (a frame's own): one frame's notice never hides
/// another origin's.
fn notice(h: &mut WebHost, api: Web3dApi, active: bool, doc: NodeId) {
    let origin = h.document_origin(doc).to_string();
    if h.gpu3d.noticed.iter().any(|(a, k, o)| (*a, *k) == (active, api) && *o == origin) { return; }
    h.gpu3d.noticed.push((active, api, origin.clone()));
    h.events_out.push(RuntimeEvent::Page(if active {
        PageEvent::Web3dActive { origin, api }
    } else {
        PageEvent::Web3dBlocked { origin, api }
    }));
}

#[cfg(feature = "webgl")]
fn webgl_state(h: &mut WebHost) -> Option<&mut WebGlHostState> {
    let backend = h.config.gpu_backend.clone()?;
    if h.gpu3d.webgl.is_none() {
        let mut st = WebGlHostState::new(backend, h.page.origin.to_string());
        if h.config.wire_profile == crate::WireProfile::SafariMacOs { st.set_strings(makepad_web_webgl::WebGlStrings::SAFARI_MACOS); }
        st.set_external_image_provider(Some(Box::new(GlImages(h.gpu3d.stage.clone()))));
        st.set_image_bitmap_provider(Some(Box::new(GlBitmaps(h.sub.codecs.bitmap_store.clone()))));
        h.gpu3d.webgl = Some(st);
    }
    h.gpu3d.webgl.as_mut()
}

#[cfg(feature = "webgl")]
struct GlImages(Stage);

#[cfg(feature = "webgl")]
impl makepad_web_webgl::ExternalImageProvider for GlImages {
    fn resolve_decoded_image(&mut self, vm: &mut makepad_js::vm::Vm, val: JsValue)
        -> Result<Option<makepad_web_webgl::DecodedImage>, makepad_js::JsException> {
        let _ = vm;
        Ok(take_staged(&self.0, val).map(|s| {
            let pixels = match s.rgba16 {
                Some(deep) => makepad_web_webgl::ExternalPixels::Rgba16(deep),
                None => makepad_web_webgl::ExternalPixels::Rgba8(s.rgba),
            };
            makepad_web_webgl::DecodedImage { width: s.width, height: s.height, pixels, origin_clean: s.origin_clean, bitmap: None }
        }))
    }
}

#[cfg(any(feature = "webgl", feature = "webgpu"))]
type Bitmaps = Rc<RefCell<crate::webcodecs_js::BitmapStore>>;

/// An `ImageBitmap`'s size, pixels (top row first), whether it is origin-clean and whether
/// they are premultiplied; a closed one has no size, which the uploads refuse.
#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn open_bitmap(store: &Bitmaps, vm: &makepad_js::vm::Vm, val: JsValue) -> Option<(u32, u32, Vec<u8>, bool, bool)> {
    let store = store.borrow();
    let (frame, clean, premultiplied) = store.bitmaps.get(&crate::messaging_js::dyn_id(vm, val, store.class?)?)?;
    let Some(f) = frame else { return Some((0, 0, Vec::new(), *clean, *premultiplied)) };
    let px = f.visible_rgba(vm.budget.max_heap_bytes).ok()?;
    Some((f.visible.w as u32, f.visible.h as u32, px, *clean, *premultiplied))
}

#[cfg(feature = "webgl")]
struct GlBitmaps(Bitmaps);

#[cfg(feature = "webgl")]
impl makepad_web_webgl::ImageBitmapProvider for GlBitmaps {
    fn resolve_image_bitmap(&mut self, vm: &mut makepad_js::vm::Vm, val: JsValue)
        -> Result<Option<makepad_web_webgl::ExternalImageData>, makepad_js::JsException> {
        Ok(open_bitmap(&self.0, vm, val).map(|(width, height, rgba8, origin_clean, premultiplied)|
            makepad_web_webgl::ExternalImageData { width, height, rgba8, origin_clean, bitmap: Some(premultiplied) }))
    }
}

#[cfg(feature = "webgpu")]
struct GpuBitmaps(Bitmaps);

#[cfg(feature = "webgpu")]
impl makepad_web_webgpu::ImageBitmapProvider for GpuBitmaps {
    fn resolve_image_bitmap(&mut self, vm: &makepad_js::vm::Vm, source: JsValue) -> Option<makepad_web_webgpu::ExternalImageData> {
        open_bitmap(&self.0, vm, source).map(|(width, height, rgba8, origin_clean, _)|
            makepad_web_webgpu::ExternalImageData { width, height, rgba8, origin_clean })
    }
}

#[cfg(feature = "webgpu")]
struct GpuImages(Stage);

#[cfg(feature = "webgpu")]
impl makepad_web_webgpu::ExternalImageProvider for GpuImages {
    fn resolve_external_image(&mut self, vm: &makepad_js::vm::Vm, source: JsValue) -> Option<makepad_web_webgpu::ExternalImageData> {
        let _ = vm;
        take_staged(&self.0, source).map(|s|
            makepad_web_webgpu::ExternalImageData { width: s.width, height: s.height, rgba8: s.rgba, origin_clean: s.origin_clean })
    }
}

/// Re-checks the origin's permission on every `requestAdapter`, so a revoked origin gets `null`.
#[cfg(feature = "webgpu")]
struct AdapterGate {
    policy: WebGpuPolicy,
    store: Option<std::sync::Arc<makepad_web_types::Web3dPermissionStore>>,
    active: Rc<std::cell::Cell<bool>>,
}

#[cfg(feature = "webgpu")]
impl WebGpuPolicyHook for AdapterGate {
    fn check_request_adapter(&mut self, origin: &str, secure: bool) -> WebGpuPolicyDecision {
        let ok = secure && (self.policy == WebGpuPolicy::AllowAll || self.store.as_ref()
            .is_some_and(|s| s.is_allowed(self.policy, origin, secure, Web3dApi::WebGpu)));
        if ok { WebGpuPolicyDecision::Allow } else { WebGpuPolicyDecision::DenySilent }
    }
    fn notify_active(&mut self, _origin: &str) { self.active.set(true); }
}

/// Realm setup: `canvas.toDataURL`, and per the gates the WebGL interfaces, `navigator.gpu`
/// with the WebGPU interfaces, or the blocked `navigator.gpu` whose adapter is `null`.
pub(crate) fn install(cx: &mut JsContext<'_>) -> JsResult<()> {
    let (gl, gpu) = with_host(cx, |vm, h| {
        let el = h.bootstrap_root_proto("HTMLCanvasElement");
        crate::js_host::method(vm, el, "toDataURL", 0, to_data_url);
        Ok((gate(h, Web3dApi::WebGl2), gate(h, Web3dApi::WebGpu)))
    })?;
    #[cfg(feature = "webgl")]
    if gl == Gate::Allowed {
        with_host(cx, |vm, h| {
            if let Some(st) = webgl_state(h) { makepad_web_webgl::install_webgl_in_vm(vm, st)?; }
            adopt_context_event(vm, h);
            Ok(())
        })?;
        wrap_gl_uploads(cx)?;
    }
    #[cfg(feature = "webgpu")]
    if gpu == Gate::Allowed {
        let mut st = with_host(cx, |_, h| {
            let backend = h.config.gpu_backend.clone().expect("gated on a backend");
            let mut st = WebGpuHostState::new(backend, h.page.origin.to_string(), secure_context(h));
            st.set_policy_hook(Some(Box::new(AdapterGate {
                policy: h.config.web_gpu_policy, store: h.config.web_3d_permissions.clone(), active: h.gpu3d.gpu_active.clone(),
            })));
            st.set_external_image_provider(Some(Box::new(GpuImages(h.gpu3d.stage.clone()))));
            st.set_image_bitmap_provider(Some(Box::new(GpuBitmaps(h.sub.codecs.bitmap_store.clone()))));
            Ok(st)
        })?;
        makepad_web_webgpu::install_webgpu(cx, &mut st)?;
        with_host(cx, |vm, h| {
            let nav = h.navigator_obj.expect("installed navigator");
            let gpu = own(vm, nav, "gpu");
            let key = vm.atoms.intern("gpu");
            vm.delete_own(nav, key);
            crate::navigator_js::navigator_getter(vm, h, "gpu", gpu);
            h.gpu3d.webgpu = Some(st);
            Ok(())
        })?;
        wrap_uploads(cx, &["GPUQueue"], &["copyExternalImageToTexture"])?;
    }
    if gpu == Gate::Blocked {
        let features = JsValue::from_obj(cx.vm.alloc_set(Some(cx.vm.realm.collection_protos[1])));
        cx.root(features);
        let features = crate::transform_stream_js::bound(cx, |_, _, a| Ok(crate::js_host::arg(a, 0)), &[features]);
        with_host(cx, |vm, h| {
            let proto = crate::messaging_js::define_interface(vm, h, "GPU", "", crate::messaging_js::illegal);
            crate::js_host::method(vm, proto, "requestAdapter", 0, blocked_request_adapter);
            crate::js_host::method(vm, proto, "getPreferredCanvasFormat", 0, |cx, _, _| Ok(cx.vm.new_string("bgra8unorm")));
            let key = vm.atoms.intern("wgslLanguageFeatures");
            vm.define_accessor(proto, key, features.as_obj().unwrap(), true, PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE));
            let blocked = vm.alloc_ordinary(Some(proto));
            crate::navigator_js::navigator_getter(vm, h, "gpu", JsValue::from_obj(blocked));
            Ok(())
        })?;
    }
    let _ = (gl, gpu);
    Ok(())
}

/// Makes `WebGLContextEvent` an `Event` interface, so the context events fired at a canvas
/// are instances of it.
#[cfg(feature = "webgl")]
fn adopt_context_event(vm: &mut Vm, h: &mut WebHost) {
    let Some(ctor) = own(vm, vm.global, "WebGLContextEvent").as_obj() else { return };
    let Some(proto) = own(vm, ctor, "prototype").as_obj() else { return };
    let event = h.bootstrap_root_proto("Event");
    vm.set_object_proto(proto, Some(event));
    let event_ctor = own(vm, event, "constructor").as_obj();
    vm.set_object_proto(ctor, event_ctor);
    h.install_proto("WebGLContextEvent", proto);
}

/// `navigator.gpu.requestAdapter()` of an origin without 3D: tells the chrome, resolves `null`.
fn blocked_request_adapter(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let doc = crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc);
        notice(h, Web3dApi::WebGpu, false, doc);
        Ok(())
    })?;
    let ctor = cx.vm.realm.promise_ctor;
    let resolve = own(cx.vm, ctor, "resolve");
    cx.call(resolve, JsValue::from_obj(ctor), &[JsValue::NULL])
}

/// Wraps the upload methods that take DOM pictures, so the picture is resolved (pixels and
/// whether it is origin-clean) with the document in reach before the original runs.
#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn wrap_uploads(cx: &mut JsContext<'_>, ifaces: &[&str], names: &[&str]) -> JsResult<()> {
    const WRAPPERS: [makepad_js::NativeCallback; 8] = [wrapped::<0>, wrapped::<1>, wrapped::<2>, wrapped::<3>,
        wrapped::<4>, wrapped::<5>, wrapped::<6>, wrapped::<7>];
    with_host(cx, |vm, h| {
        for iface in ifaces {
            let Some(ctor) = own(vm, vm.global, iface).as_obj() else { continue };
            let Some(proto) = own(vm, ctor, "prototype").as_obj() else { continue };
            for name in names {
                let Some(orig) = own(vm, proto, name).as_obj() else { continue };
                let slot = h.gpu3d.originals.len();
                let Some(&wrapper) = WRAPPERS.get(slot) else { continue };
                h.gpu3d.originals.push(orig);
                // The wrapper stands in for the operation: as enumerable as the original.
                let key = vm.atoms.intern(name);
                let flags = vm.own_flags(proto, key).unwrap_or(makepad_js::PropFlags::HIDDEN);
                let function = vm.new_native_fn(name, 6, wrapper, false);
                vm.define_value(proto, key, JsValue::from_obj(function), flags);
            }
        }
        Ok(())
    })
}

#[cfg(feature = "webgl")]
fn wrap_gl_uploads(cx: &mut JsContext<'_>) -> JsResult<()> {
    if with_host(cx, |_, h| Ok(std::mem::replace(&mut h.gpu3d.gl_wrapped, true)))? { return Ok(()); }
    wrap_uploads(cx, &["WebGLRenderingContext", "WebGL2RenderingContext"],
        &["texImage2D", "texSubImage2D", "texImage3D", "texSubImage3D"])
}

#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn wrapped<const SLOT: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let source = match args.first() {
        Some(&first) if first.is_object() => Some(cx.get_named(first, "source")?),
        _ => None,
    };
    let orig = with_host(cx, |vm, h| {
        for v in args.iter().copied().chain(source).filter(|v| v.is_object()) {
            // An `ImageBitmap` resolves through the bitmap provider; a `VideoFrame` hands over its pixels.
            if crate::webcodecs_js::bitmap_premultiplied(vm, h, v).is_some() { break; }
            if let (Some(obj), Some((width, height, rgba, origin_clean))) = (v.as_obj(), crate::webcodecs_js::bitmap_rgba(vm, h, v)) {
                *h.gpu3d.stage.borrow_mut() = Some(Staged { obj, width, height, rgba, origin_clean,
                    #[cfg(feature = "webgl")] rgba16: None });
                break;
            }
            let Some(n) = h.try_id(vm, v, HostClass::Node)
                .and_then(|id| std::num::NonZeroU32::new(id as u32)).map(NodeId)
                .or_else(|| crate::offscreen_js::canvas_node(vm, h, v)) else { continue };
            let (Some(obj), Some((width, height, rgba, origin_clean))) = (v.as_obj(), dom_picture(h, n)) else { continue };
            *h.gpu3d.stage.borrow_mut() = Some(Staged { obj, width, height, rgba, origin_clean,
                #[cfg(feature = "webgl")] rgba16: deep_picture(h, n) });
            break;
        }
        Ok(h.gpu3d.originals[SLOT])
    })?;
    let result = cx.call(JsValue::from_obj(orig), this, args);
    with_host(cx, |_, h| { *h.gpu3d.stage.borrow_mut() = None; Ok(()) })?;
    result
}

/// The pixels of an `<img>`, `<canvas>` or `<video>`, and whether the page may read them: a
/// picture from another origin is never clean (pictures are fetched without CORS).
#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn dom_picture(h: &mut WebHost, n: NodeId) -> Option<(u32, u32, Vec<u8>, bool)> {
    let data = h.page.dom.element_data(n)?;
    if data.is_html("canvas") {
        if let Some(s) = h.canvases.get(&n) { return Some((s.width, s.height, s.srgb8().into_owned(), s.origin_clean)); }
        let (w, ht) = crate::canvas2d::canvas_dimensions(data);
        let clean = canvas_origin_clean(h, n);
        return readback(h, n).map(|(w, ht, px)| (w, ht, px, clean))
            .or_else(|| Some((w, ht, vec![0; w as usize * ht as usize * 4], true)));
    }
    // The element's own document resolves it (a frame's base and origin, not the page's).
    let doc = h.owner_document(n);
    if data.is_html("img") {
        let idx = h.page.pictures.images.get(&n).copied().or_else(|| h.media.node_image.get(&n).copied())?;
        let clean = picture_clean(h, doc, n, idx);
        if let Some(crate::tree_build::ImageState::Svg { intrinsic, .. }) = h.page.pictures.states.get(idx).copied() {
            let w_attr = data.attr("width").and_then(|s| s.trim().parse::<u32>().ok());
            let h_attr = data.attr("height").and_then(|s| s.trim().parse::<u32>().ok());
            // An SVG that states no size of its own has no pixels until the element gives it one.
            let own = |v: Option<f32>| v.map_or(0, |v| v.round().max(0.0) as u32);
            let (w, ht) = (w_attr.unwrap_or_else(|| own(intrinsic.abs_w)), h_attr.unwrap_or_else(|| own(intrinsic.abs_h)));
            if w == 0 || ht == 0 {
                return Some((0, 0, Vec::new(), clean));
            }
            if let Some((_, _, rgba)) = h.page.pictures.raster_rgba.get(&idx).filter(|(cw, ch, _)| (*cw, *ch) == (w, ht)) {
                return Some((w, ht, (**rgba).clone(), clean));
            }
            let text = h.page.pictures.svg_text.get(&idx)?;
            let pic = makepad_web_paint::SvgPicture::parse(text)?;
            let fb = makepad_web_paint::rasterize_svg_document(&pic.doc, w, ht, false);
            if w_attr.is_none() && h_attr.is_none() {
                crate::media_js::cache_image_rgba(h, idx, fb.width, fb.height, fb.rgba.clone().into());
            }
            return Some((fb.width, fb.height, fb.rgba, clean));
        }
        return h.page.pictures.raster_rgba.get(&idx).map(|(w, ht, px)| (*w, *ht, (**px).clone(), clean));
    }
    if data.is_html("video") {
        let clean = video_clean(h, n);
        return h.media_playback.video_frame_rgba(n).map(|(w, ht, px)| (w, ht, px, clean));
    }
    None
}

/// The pixels of `<img>` `n` as decoded, sized as `dom_picture` reports them, when its file
/// holds sixteen bits per component.
#[cfg(feature = "webgl")]
fn deep_picture(h: &WebHost, n: NodeId) -> Option<Vec<u16>> {
    if !h.page.dom.element_data(n)?.is_html("img") { return None; }
    let idx = h.page.pictures.images.get(&n).copied().or_else(|| h.media.node_image.get(&n).copied())?;
    h.page.pictures.raster_samples.get(&idx).filter(|s| s.deep)?.rgba16.clone()
}

/// Whether `<video>` `n`'s frames may be read by its document: the player did not taint them
/// (an answer that left the origin without CORS), and a `src` is of that origin or `data:`/`blob:`.
pub(crate) fn video_clean(h: &WebHost, n: NodeId) -> bool {
    if h.media_playback.players.get(&n).is_some_and(|p| p.taint_flag.load(std::sync::atomic::Ordering::Acquire)) { return false; }
    let doc = h.owner_document(n);
    // The resource in use: the element's `src`, else the `<source>` its load picked.
    let chosen = h.media_playback.players.get(&n).map(|p| p.current_src.as_str()).filter(|s| !s.is_empty());
    h.page.dom.element_data(n).and_then(|d| d.attr("src")).or(chosen).is_none_or(|src| {
        makepad_web_net::Url::parse_with_base(src, &h.document_base(doc)).ok()
            .is_some_and(|url| matches!(url.scheme(), "data" | "blob") || url.origin() == h.document_origin(doc))
    })
}

/// Whether `<img>` `n`'s picture `idx` may be read by `doc`: its selected URL (`srcset` as
/// well as `src`) is of that origin or `data:`/`blob:`, or it was fetched in CORS mode
/// (`crossorigin`), whose load fails unless the server allowed it.
pub(crate) fn picture_clean(h: &WebHost, doc: NodeId, n: NodeId, idx: usize) -> bool {
    // An opaque answer (a no-CORS redirect chain that left the origin) never is.
    if h.page.pictures.opaque.contains(&idx) { return false; }
    let cors = h.page.image_meta.get(&idx).is_some_and(|&(_, c)| c != crate::session_ext::CorsSetting::NoCors);
    cors || crate::media_js::selected_image_url(h, n)
        .is_some_and(|u| matches!(u.scheme(), "data" | "blob") || u.origin() == h.document_origin(doc))
}

const MAX_GPU_CANVASES_PER_PAGE: usize = 64;

/// `canvas.getContext("webgl" | "experimental-webgl" | "webgl2" | "webgpu" | other)`.
pub(crate) fn get_context(cx: &mut JsContext<'_>, t: JsValue, kind: &str, attrs: JsValue) -> JsResult<JsValue> {
    let api = match kind {
        "webgl" | "experimental-webgl" => Some(Web3dApi::WebGl1),
        "webgl2" => Some(Web3dApi::WebGl2),
        "webgpu" => Some(Web3dApi::WebGpu),
        _ => None,
    };
    let step = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let data = h.page.dom.element_data(n).filter(|e| e.is_html("canvas")).ok_or_else(|| vm.type_error("Expected canvas"))?;
        let (w, ht) = crate::canvas2d::canvas_dimensions(data);
        if crate::offscreen_js::placeholder_locked(h, n) {
            return Err(h.dom_exception(vm, "InvalidStateError", "The canvas transferred its control to an OffscreenCanvas"));
        }
        let Some(api) = api else { return Ok(Err(JsValue::NULL)) };
        if h.canvases.contains_key(&n) { return Ok(Err(JsValue::NULL)); }
        if let Some(c) = h.gpu3d.canvases.get(&n) { return Ok(Err(if c.api == api { c.obj } else { JsValue::NULL })); }
        let doc = h.owner_document(n);
        Ok(match gate_for(h, api, doc) {
            Gate::Hidden => Err(JsValue::NULL),
            Gate::Blocked => { notice(h, api, false, doc); Err(JsValue::NULL) }
            Gate::Allowed if h.gpu3d.canvases.len() >= MAX_GPU_CANVASES_PER_PAGE => Err(JsValue::NULL),
            Gate::Allowed => Ok((n, w, ht, api)),
        })
    })?;
    let (n, w, ht, api) = match step { Ok(v) => v, Err(v) => return Ok(v) };
    let _ = (n, w, ht, attrs);
    match api {
        #[cfg(feature = "webgl")]
        Web3dApi::WebGl1 | Web3dApi::WebGl2 => {
            let opts = makepad_web_webgl::parse_context_options(cx, attrs)?;
            let made = with_host(cx, |vm, h| {
                let canvas = context_canvas(vm, h, n);
                let Some(st) = webgl_state(h) else { return Ok(Ok(None)) };
                // A canvas with no area still has a drawing buffer: the smallest one.
                Ok(makepad_web_webgl::create_webgl_context(vm, st, canvas, w.max(1), ht.max(1), api == Web3dApi::WebGl2, opts)
                    .map(|(id, obj)| { register(h, n, api, id.0, obj, (w, ht)); Some(obj) }))
            })?;
            let made = match made {
                Ok(made) => made,
                Err(e) => {
                    let makepad_js::JsException::Thrown(thrown) = e else { return Err(e) };
                    let why = cx.to_string(thrown)?.to_string();
                    with_host(cx, |_, h| { h.console(2, format!("{kind}: the GPU could not make a context: {why}")); Ok(()) })?;
                    None
                }
            };
            if made.is_some() { wrap_gl_uploads(cx)?; }
            Ok(made.unwrap_or(JsValue::NULL))
        }
        #[cfg(feature = "webgpu")]
        Web3dApi::WebGpu => with_host(cx, |vm, h| {
            let canvas = context_canvas(vm, h, n);
            let Some(st) = h.gpu3d.webgpu.as_mut() else { return Ok(JsValue::NULL) };
            let (id, obj) = st.create_canvas_context_obj(vm, canvas, w, ht);
            register(h, n, api, id, obj, (w, ht));
            Ok(obj)
        }),
        #[allow(unreachable_patterns)]
        _ => Ok(JsValue::NULL),
    }
}

/// What a new context of canvas `n` reports as its `canvas`: the `OffscreenCanvas` asking, else
/// the element.
#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn context_canvas(vm: &mut makepad_js::vm::Vm, h: &mut WebHost, n: NodeId) -> JsValue {
    match h.sub.codecs.offscreen_call {
        Some(offscreen) => offscreen,
        None => h.wrap_node(vm, n),
    }
}

#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn register(h: &mut WebHost, n: NodeId, api: Web3dApi, ctx: u64, obj: JsValue, size: (u32, u32)) {
    let handle = CanvasHandle(u64::from(n.0.get()));
    h.gpu3d.canvases.insert(n, Canvas3d { api, ctx, obj, handle, size });
    h.page.pictures.canvases.insert(n, handle);
    let doc = h.owner_document(n);
    h.mark_layout_dirty_for(doc);
    notice(h, api, true, doc);
}

/// Canvas `n` is gone (its node was freed, or its frame's document was replaced): a WebGL
/// context of it ends here, and its GPU memory is free for the next one.
pub(crate) fn release(h: &mut WebHost, n: NodeId) {
    if let Some(s) = h.canvases.get_mut(&n) { s.gpu = None; }
    h.gpu3d.bitmaps.lost.retain(|&lost| lost != n);
    if h.gpu3d.offscreen.release(n) {
        if let Some(handle) = h.page.pictures.canvases.remove(&n) {
            h.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveCanvas { handle }));
        }
    }
    if h.gpu3d.canvases.get(&n).is_none_or(|c| c.api == Web3dApi::WebGpu) { return; }
    let Some(c) = h.gpu3d.canvases.remove(&n) else { return };
    h.page.pictures.canvases.remove(&n);
    h.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveCanvas { handle: c.handle }));
    #[cfg(feature = "webgl")]
    if let Some(st) = &mut h.gpu3d.webgl { st.destroy_context(WebGlContextId(c.ctx)); }
}

/// A frame's document `doc` was replaced by the next one: its WebGL contexts go with it.
pub(crate) fn release_document(h: &mut WebHost, doc: NodeId) {
    let gone: Vec<NodeId> = h.gpu3d.canvases.keys().chain(h.canvases.keys())
        .chain(h.page.pictures.placeholder_sizes.keys()).copied().filter(|&n| h.owner_document(n) == doc).collect();
    for n in gone { release(h, n); }
}

/// A 3D canvas's `width`/`height` were set: its drawing buffer follows a new size, and keeps
/// its contents when the size is the one it has.
pub(crate) fn resize(h: &mut WebHost, n: NodeId, w: u32, ht: u32) {
    let Some(c) = h.gpu3d.canvases.get_mut(&n) else { return };
    if std::mem::replace(&mut c.size, (w, ht)) == (w, ht) { return; }
    let (api, ctx) = (c.api, c.ctx);
    #[cfg(feature = "webgl")]
    if api != Web3dApi::WebGpu {
        if let Some(st) = &mut h.gpu3d.webgl { st.resize_context(WebGlContextId(ctx), w.max(1), ht.max(1)); }
    }
    #[cfg(feature = "webgpu")]
    if api == Web3dApi::WebGpu {
        if let Some(st) = &mut h.gpu3d.webgpu { let _ = st.resize_canvas_context(ctx, w, ht); }
    }
    let _ = (api, ctx, w, ht);
}

/// The pixels of a 3D canvas's drawing buffer as an image source or export: straight
/// (unpremultiplied) RGBA, top row first.
pub(crate) fn readback(h: &mut WebHost, n: NodeId) -> Option<(u32, u32, Vec<u8>)> {
    let c = h.gpu3d.canvases.get(&n)?;
    let (api, ctx) = (c.api, c.ctx);
    let _ = ctx;
    match api {
        #[cfg(feature = "webgl")]
        Web3dApi::WebGl1 | Web3dApi::WebGl2 => h.gpu3d.webgl.as_mut()?.readback_context_rgba8(WebGlContextId(ctx)).ok(),
        #[cfg(feature = "webgpu")]
        Web3dApi::WebGpu => {
            let (w, ht) = crate::canvas2d::canvas_dimensions(h.page.dom.element_data(n)?);
            let px = h.gpu3d.webgpu.as_mut()?.readback_canvas(ctx, [0, 0, w.max(1), ht.max(1)]).ok()?;
            Some((w.max(1), ht.max(1), px))
        }
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// `OffscreenCanvas.transferToImageBitmap()` took a 3D canvas's frame: its drawing buffer (or
/// WebGPU texture) starts again cleared.
pub(crate) fn clear_drawing_buffer(h: &mut WebHost, n: NodeId) {
    let Some(c) = h.gpu3d.canvases.get(&n) else { return };
    let (api, ctx) = (c.api, c.ctx);
    #[cfg(feature = "webgl")]
    if api != Web3dApi::WebGpu {
        if let Some(st) = &mut h.gpu3d.webgl { st.clear_drawing_buffer(WebGlContextId(ctx)); }
    }
    #[cfg(feature = "webgpu")]
    if api == Web3dApi::WebGpu {
        if let Some(st) = &mut h.gpu3d.webgpu { st.clear_canvas(ctx); }
    }
    let _ = (api, ctx);
}

/// A 2D or WebGL canvas fed a cross-origin picture is tainted: it may no longer be read back.
pub(crate) fn canvas_origin_clean(h: &WebHost, n: NodeId) -> bool {
    if let Some(s) = h.canvases.get(&n) { return s.origin_clean; }
    let Some(c) = h.gpu3d.canvases.get(&n) else { return true };
    let _ = c;
    #[cfg(feature = "webgl")]
    if c.api != Web3dApi::WebGpu {
        return h.gpu3d.webgl.as_ref().is_none_or(|s| s.is_context_origin_clean(WebGlContextId(c.ctx)));
    }
    true
}

/// `HTMLCanvasElement.toDataURL()`: always a PNG; a tainted canvas throws `SecurityError`.
fn to_data_url(cx: &mut JsContext<'_>, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let data = h.page.dom.element_data(n).filter(|e| e.is_html("canvas")).ok_or_else(|| vm.type_error("Expected canvas"))?;
        let (w, ht) = crate::canvas2d::canvas_dimensions(data);
        if w == 0 || ht == 0 { return Ok(vm.new_string("data:,")); }
        if !canvas_origin_clean(h, n) {
            return Err(h.dom_exception(vm, "SecurityError", "Tainted canvases may not be exported."));
        }
        if h.canvases.get(&n).is_some_and(|s| s.has_open_layers()) {
            return Err(h.dom_exception(vm, "InvalidStateError", "The canvas has open layers"));
        }
        let png = match h.canvases.get(&n) {
            Some(s) if s.width == 0 || s.height == 0 => return Ok(vm.new_string("data:,")),
            Some(s) => crate::elem_bindings::encode_surface_png(s),
            None => {
                let (w, ht, px) = readback(h, n).unwrap_or_else(|| (w, ht, vec![0; w as usize * ht as usize * 4]));
                if w == 0 || ht == 0 { return Ok(vm.new_string("data:,")); }
                encode_png(w, ht, &px)
            }
        };
        let b64 = makepad_base64::base64_encode(&png, &makepad_base64::BASE64_STANDARD);
        Ok(vm.new_string(&format!("data:image/png;base64,{}", String::from_utf8_lossy(&b64))))
    })
}

/// A PNG of `width * height` 8-bit sRGB RGBA pixels.
pub(crate) fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    encode_png_samples(width, height, 8, None, rgba)
}

/// A PNG of RGBA samples of `depth` bits (16-bit ones big-endian), with a `cICP` chunk where
/// `cicp` names a space other than sRGB: one IDAT of stored (uncompressed) deflate blocks.
pub(crate) fn encode_png_samples(width: u32, height: u32, depth: u8, cicp: Option<[u8; 4]>, rgba: &[u8]) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 { crc = if crc & 1 != 0 { 0xEDB8_8320 ^ (crc >> 1) } else { crc >> 1 }; }
        }
        !crc
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    let row = width as usize * 4 * usize::from(depth / 8);
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0);
        let line = rgba.get(y * row..(y + 1) * row);
        raw.extend_from_slice(line.unwrap_or(&[]));
        raw.resize((row + 1) * (y + 1), 0);
    }
    let mut z = vec![0x78, 0x01];
    let blocks = raw.chunks(65_535).collect::<Vec<_>>();
    for (i, block) in blocks.iter().enumerate() {
        z.push(u8::from(i + 1 == blocks.len()));
        let len = block.len() as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(block);
    }
    if blocks.is_empty() { z.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]); }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw { a = (a + u32::from(byte)) % 65_521; b = (b + a) % 65_521; }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[depth, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    if let Some(cicp) = cicp { chunk(&mut out, b"cICP", &cicp); }
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

impl PageSession {
    /// One turn's 3D work, before the canvases go out: a revoked origin loses its contexts,
    /// context-lost events and `device.lost` are delivered, and each dirty canvas presents.
    pub(crate) fn flush_web_3d(&mut self, events: &mut Events) {
        // A 2D canvas whose GPU bitmap went with its device hears `contextlost`; unless the
        // page cancels it, the bitmap is back, cleared, and `contextrestored` follows.
        for n in std::mem::take(&mut self.host.gpu3d.bitmaps.lost) {
            if !self.host.canvases.contains_key(&n) { continue; }
            let target = crate::events_extra::FireTarget::Canvas(n);
            if self.fire_at(target, "contextlost", "Event", false, true, Default::default(), events) {
                let Some(surface) = self.host.canvases.get_mut(&n) else { continue };
                surface.context_loss = crate::canvas2d::ContextLoss::None;
                self.fire_at(target, "contextrestored", "Event", false, false, Default::default(), events);
            }
        }
        if !self.host.gpu3d.in_use() { return; }
        if !self.host.gpu3d.revoked {
            let lost = self.host.gpu3d.canvases.values().any(|c| gate(&self.host, c.api) != Gate::Allowed);
            #[cfg(feature = "webgpu")]
            let lost = lost || (self.host.gpu3d.webgpu.is_some() && gate(&self.host, Web3dApi::WebGpu) != Gate::Allowed);
            if lost { self.revoke_web_3d(events); }
        }
        #[cfg(feature = "webgl")]
        let notices = self.host.gpu3d.webgl.as_mut().map(|s| s.poll_events()).unwrap_or_default();
        #[cfg(feature = "webgl")]
        for notice in notices {
            let (ctx, canvas, kind, reason) = match notice {
                WebGlContextEventNotice::ContextLost { ctx_id, canvas_obj, reason } => (ctx_id, canvas_obj, "webglcontextlost", reason),
                WebGlContextEventNotice::ContextRestored { ctx_id, canvas_obj } => (ctx_id, canvas_obj, "webglcontextrestored", String::new()),
                WebGlContextEventNotice::Diagnostic { message, .. } => {
                    self.host.console(2, format!("WebGL: {message}"));
                    continue;
                }
            };
            // The context's `canvas` hears it: the element, or the `OffscreenCanvas` that made it.
            let mut allowed = true;
            if self.host.gpu3d.node_of(Web3dApi::WebGl1, ctx.0).is_some() {
                let init = crate::events_extra::EventInit { strings: &[("statusMessage", reason.as_str())], ..Default::default() };
                allowed = self.fire_at(crate::events_extra::FireTarget::Object(canvas), kind, "WebGLContextEvent", false, true, init, events);
            }
            // Only a handler that prevented the default lets `restoreContext()` bring the context back.
            if kind == "webglcontextlost" {
                if let Some(st) = &mut self.host.gpu3d.webgl { st.finish_context_lost_event(ctx, !allowed); }
            }
        }
        #[cfg(feature = "webgpu")]
        if self.host.gpu3d.webgpu.is_some() {
            if let Some(js) = &mut self.js {
                let r = js.with_context(Some(&mut self.host), makepad_web_webgpu::poll_devices);
                if let Err(e) = r { self.report_error(e); }
            }
            let doc = self.host.page.doc;
            if self.host.gpu3d.gpu_active.replace(false) { notice(&mut self.host, Web3dApi::WebGpu, true, doc); }
            self.microtasks(events);
        }
        self.present_web_3d(events);
        // A submitted map or queue promise can still be waiting for its
        // fence when a page has no script timers or animation callbacks.
        #[cfg(feature = "webgpu")]
        if self.host.gpu3d.webgpu.as_ref().is_some_and(WebGpuHostState::has_pending_submissions) {
            if let Some(wake) = &self.host.config.wake { wake(); }
        }
    }

    fn present_web_3d(&mut self, events: &mut Events) {
        let h = &mut self.host;
        #[cfg(not(any(feature = "webgl", feature = "webgpu")))]
        let frames: Vec<(Web3dApi, u64, makepad_web_types::GpuCanvasSurface)> = Vec::new();
        #[cfg(any(feature = "webgl", feature = "webgpu"))]
        let mut frames = Vec::new();
        #[cfg(feature = "webgl")]
        {
            let active_gl_ids: Vec<WebGlContextId> = h.gpu3d.canvases.iter()
                .filter(|(&n, c)| c.api != Web3dApi::WebGpu && (h.gpu3d.offscreen.has_worker(n) || h.is_in_active_doc(n)))
                .map(|(_, c)| WebGlContextId(c.ctx))
                .collect();
            if let Some(st) = &mut h.gpu3d.webgl {
                for (id, res) in st.present_dirty_contexts_if(|id| active_gl_ids.contains(&id)) {
                    match res {
                        Ok(surface) => frames.push((Web3dApi::WebGl1, id.0, surface)),
                        Err(e) => h.events_out.push(RuntimeEvent::Page(PageEvent::Console { level: 2, message: format!("WebGL: {e}") })),
                    }
                }
            }
        }
        #[cfg(feature = "webgpu")]
        if let Some(st) = &mut h.gpu3d.webgpu {
            for p in st.present_dirty_canvases() { frames.push((Web3dApi::WebGpu, p.ctx_id, p.surface)); }
        }
        for (api, ctx, surface) in frames {
            let Some((n, handle)) = h.gpu3d.node_of(api, ctx) else { continue };
            // A canvas of an active frame's document draws as well as one of the page's.
            if h.gpu3d.offscreen.has_worker(n) || h.is_in_active_doc(n) {
                h.gpu3d.offscreen.submit(n, ResourceOp::PutCanvasGpu { handle, surface }, events);
            }
        }
    }

    /// The origin's 3D permission is gone: every context of this document is lost now, the
    /// backend frees the origin's GPU memory, and the renderer drops the canvases' frames.
    pub(crate) fn revoke_web_3d(&mut self, events: &mut Events) {
        let reason = "3D graphics were turned off for this site";
        self.host.gpu3d.revoked = true;
        #[cfg(feature = "webgl")]
        if let Some(st) = &mut self.host.gpu3d.webgl { st.lose_all_contexts(reason); }
        #[cfg(feature = "webgpu")]
        if self.host.gpu3d.webgpu.is_some() {
            if let Some(js) = &mut self.js {
                let r = js.with_context(Some(&mut self.host), |cx| makepad_web_webgpu::destroy_origin_devices(cx, reason));
                if let Err(e) = r { self.report_error(e); }
            }
        }
        if let Some(backend) = &self.host.config.gpu_backend { backend.destroy_origin(&self.host.page.origin.to_string()); }
        for c in self.host.gpu3d.canvases.values() {
            events.push(RuntimeEvent::Resource(ResourceOp::RemoveCanvas { handle: c.handle }));
        }
        let _ = reason;
    }
}
