//! `makepados_host_api` for the window manager's world: what MakepadOS's resident JIT image
//! offers the window manager and the apps, as safe functions. The store holds this file as
//! `/apps/host_api/src/lib.rs`, with the window manager's `surface.rs`, `input.rs` and
//! `font8x16.rs` beside it (the same files as `os/wm/src/`): the C-ABI types, key
//! codes and the font are one source for the window manager, the apps and the image.
//!
//! The `mkp_*` functions behind these are the image's (`relax_host/src/wm_bridge.rs`); an app
//! reaches its surface only through `Surface`, and the image checks on every call that the
//! surface belongs to the calling domain.
//!
//! The GPU (`relax_host/src/nv_bridge.rs`): `GpuBuf` (VRAM a domain owns, within its quota),
//! `GpuKernel` (an MKPSASS1 kernel it loaded), `gpu_wait_fence`; a surface can show a `GpuBuf`
//! with no copy through the CPU (`Surface::commit_gpu`). The `*_raw` functions take bare handles
//! and addresses, for a program that tests what the image refuses. The window manager's GPU
//! compositor: `wm_gpu_available`, `wm_gpu_present_scene`, `wm_gpu_stats`.
//!
//! The hardware H.264 encoder (`relax_host/src/hwenc_bridge.rs`), whichever the machine has:
//! `hwenc_caps`, `hwenc_encode_frame`, `hwenc_encode_surface`.

pub mod font8x16;
pub mod input;
mod input_abi;
pub mod surface;

use input::EvdevEvent;
use surface::{WmFrameSnapshot, WmGpuFrameDesc, WmGpuOp, WmGpuStats, WmInputEvent, WmRect, WmSurfaceDesc};

/// What `gpu_info` reports: the GPU and the screen a domain draws to (40 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuDeviceInfo {
    pub vram_bytes: u64,
    pub sm_count: u32,
    pub cc_major: u32,
    pub cc_minor: u32,
    pub compute_class: u32,
    pub copy_class: u32,
    pub fb_width: u32,
    pub fb_height: u32,
    /// 1 RGBX, 2 BGRX (0: no screen).
    pub fb_format: u32,
}

extern "C" {
    fn mkp_domain_should_stop() -> u32;
    fn mkp_getrandom(out: *mut u8, len: usize) -> usize;
    fn mkp_wall_clock_secs() -> u64;
    fn mkp_monotonic_ns() -> u64;
    fn mkp_wm_screen_info(out_w: *mut u32, out_h: *mut u32) -> i32;
    fn mkp_wm_surface_create(title_ptr: *const u8, title_len: usize, w: u32, h: u32, out: *mut WmSurfaceDesc) -> i32;
    fn mkp_wm_surface_resize(surface_id: u32, w: u32, h: u32, out: *mut WmSurfaceDesc) -> i32;
    fn mkp_wm_surface_commit(surface_id: u32, dirty_x: u32, dirty_y: u32, dirty_w: u32, dirty_h: u32) -> i32;
    fn mkp_wm_surface_blit(surface_id: u32, x: u32, y: u32, w: u32, h: u32, src_rgbx: *const u32, src_len: usize) -> i32;
    fn mkp_wm_surface_destroy(surface_id: u32) -> i32;
    fn mkp_wm_poll_event(surface_id: u32, out: *mut WmInputEvent, timeout_ms: u32) -> i32;
    fn mkp_wm_wait_work(last_seq: u32, timeout_ms: u32) -> u32;
    fn mkp_wm_pop_global_input(out: *mut WmInputEvent) -> i32;
    fn mkp_wm_dispatch_event(surface_id: u32, ev: *const WmInputEvent) -> i32;
    fn mkp_wm_list_surfaces(out_ids: *mut u32, cap: usize) -> usize;
    fn mkp_wm_read_surface_front(surface_id: u32, out_desc: *mut WmSurfaceDesc, out_title: *mut u8, title_cap: usize, out_pixels: *mut u32, cap_pixels: usize) -> i32;
    fn mkp_wm_present_frame(pixels: *const u32, w: u32, h: u32, dirty: *const WmRect, cursor_x: u16, cursor_y: u16, cursor_shape: u8, cursor_visible: u8) -> i32;
    fn mkp_wm_wait_frame(last_frame_seq: u64, timeout_ms: u32, out_meta: *mut WmFrameSnapshot, out_pixels: *mut u32, cap_pixels: usize) -> i32;
    fn mkp_input_inject(ev: *const WmInputEvent) -> i32;
    fn mkp_gpu_info(out: *mut GpuDeviceInfo) -> i32;
    fn mkp_gpu_alloc(bytes: u64, align: u64, out_handle: *mut u32, out_gpu_va: *mut u64) -> i32;
    fn mkp_gpu_free(handle: u32) -> i32;
    fn mkp_gpu_upload(handle: u32, offset: u64, src: *const u8, len: usize) -> i32;
    fn mkp_gpu_download(handle: u32, offset: u64, dst: *mut u8, len: usize) -> i32;
    fn mkp_gpu_load_kernel(bin: *const u8, bin_len: usize, out_pipe: *mut u32) -> i32;
    fn mkp_gpu_unload_kernel(pipe: u32) -> i32;
    fn mkp_gpu_dispatch(pipe: u32, gx: u32, gy: u32, gz: u32, params: *const u8, params_len: usize, out_fence: *mut u64) -> i32;
    fn mkp_gpu_wait_fence(fence: u64, timeout_ms: u32) -> i32;
    fn mkp_gpu_domain_bytes() -> u64;
    fn mkp_gpu_channel_id() -> i32;
    fn mkp_wm_gpu_available() -> i32;
    fn mkp_wm_surface_commit_gpu(surface_id: u32, gpu_handle: u32, src_pitch: u32, dirty_x: u32, dirty_y: u32, dirty_w: u32, dirty_h: u32) -> i32;
    fn mkp_wm_gpu_present_scene(desc: *const WmGpuFrameDesc, ops: *const WmGpuOp, op_count: usize, chrome: *const u32, chrome_len: usize) -> i32;
    fn mkp_wm_gpu_stats(out: *mut WmGpuStats) -> i32;
    fn mkp_hwenc_caps(out_kind: *mut u32, out_kbps: *mut u32, out_flags: *mut u32, name_buf: *mut u8, name_cap: usize) -> i32;
    fn mkp_hwenc_encode_frame(rgbx: *const u32, w: u32, h: u32, force_key: u32, out: *mut u8, out_cap: usize, out_is_key: *mut u32) -> i64;
    fn mkp_hwenc_encode_surface(handle: u64, stride_bytes: u32, format: u32, w: u32, h: u32, force_key: u32, out: *mut u8, out_cap: usize, out_is_key: *mut u32) -> i64;
    fn mkp_input_poll_events(out: *mut EvdevEvent, cap: usize, timeout_ns: i64) -> i64;
    fn mkp_wm_take_event_bytes(surface_id: u32, payload_id: u32, dst: *mut u8, cap: usize) -> i64;
    fn mkp_wm_clipboard_set(slot: u32, data: *const u8, len: usize) -> i32;
    fn mkp_wm_clipboard_read(slot: u32, surface_id: u32, dst: *mut u8, cap: usize) -> i64;
    fn mkp_wm_set_keyboard_layout(layout_id: u32) -> i32;
    fn mkp_wm_return_os() -> u32;
    fn mkp_wm_switch_os(confirm: u64) -> i32;
}

/// Whether the domain was asked to return from its loop.
pub fn should_stop() -> bool {
    unsafe { mkp_domain_should_stop() != 0 }
}

/// Nanoseconds of the machine's monotonic clock.
pub fn monotonic_ns() -> u64 {
    unsafe { mkp_monotonic_ns() }
}

/// Fills the complete buffer with kernel entropy. An incomplete read cannot seed TLS.
pub fn fill_random(out: &mut [u8]) {
    assert_eq!(unsafe { mkp_getrandom(out.as_mut_ptr(), out.len()) }, out.len(), "kernel entropy unavailable");
}

/// UTC seconds since the Unix epoch.
pub fn wall_clock_secs() -> u64 {
    unsafe { mkp_wall_clock_secs() }
}

/// The screen's width and height in pixels; (0, 0) without a screen.
pub fn screen_info() -> (u32, u32) {
    let (mut w, mut h) = (0u32, 0u32);
    if unsafe { mkp_wm_screen_info(&mut w, &mut h) } != 0 {
        return (0, 0);
    }
    (w, h)
}

/// An app's window: a surface of `0x00RRGGBB` pixels the window manager shows.
///
/// The app draws into the back buffer (`pixels_mut`, or `blit` for a copy the image checks)
/// and `commit`s what it drew; the window manager reads only committed pixels. A `Surface` is
/// not given back when it is dropped: `destroy` does that (a domain that ends or crashes has
/// its surfaces destroyed by the image).
pub struct Surface {
    desc: WmSurfaceDesc,
}

impl Surface {
    /// A new surface `w` x `h` titled `title`. `Err`: the image's negative error number.
    pub fn create(title: &str, w: u32, h: u32) -> Result<Surface, i32> {
        let mut desc = WmSurfaceDesc::default();
        let r = unsafe { mkp_wm_surface_create(title.as_ptr(), title.len(), w, h, &mut desc) };
        if r < 0 {
            return Err(r);
        }
        Ok(Surface { desc })
    }

    pub fn id(&self) -> u32 {
        self.desc.surface_id
    }

    pub fn width(&self) -> u32 {
        self.desc.width
    }

    pub fn height(&self) -> u32 {
        self.desc.height
    }

    /// Pixels from one row of `pixels_mut` to the next.
    pub fn stride(&self) -> u32 {
        self.desc.stride
    }

    /// The back buffer: `stride * height` pixels, `0x00RRGGBB`. Valid until the next `resize`
    /// (which needs this borrow to have ended).
    pub fn pixels_mut(&mut self) -> &mut [u32] {
        let len = self.desc.stride as usize * self.desc.height as usize;
        if self.desc.back_ptr == 0 || len == 0 {
            return &mut [];
        }
        // The image keeps the buffer mapped while the surface exists at this size; only this
        // domain may resize or destroy it, and both take `self` mutably or by value.
        unsafe { std::slice::from_raw_parts_mut(self.desc.back_ptr as *mut u32, len) }
    }

    /// A new size: fresh buffers (what was drawn is gone). `Err`: the image's error number.
    pub fn resize(&mut self, w: u32, h: u32) -> Result<(), i32> {
        let mut desc = WmSurfaceDesc::default();
        let r = unsafe { mkp_wm_surface_resize(self.desc.surface_id, w, h, &mut desc) };
        if r < 0 {
            return Err(r);
        }
        self.desc = desc;
        Ok(())
    }

    /// Hands the window manager what was drawn in `dirty` (all of it: `None`). 0, or the
    /// image's negative error number.
    pub fn commit(&mut self, dirty: Option<WmRect>) -> i32 {
        let d = dirty.unwrap_or_default();
        unsafe { mkp_wm_surface_commit(self.desc.surface_id, d.x.max(0) as u32, d.y.max(0) as u32, d.w, d.h) }
    }

    /// Copies `src` (`w` x `h`, rows `w` apart) into the back buffer at `(x, y)`; the image
    /// checks every bound. 0, or a negative error number.
    pub fn blit(&self, x: u32, y: u32, w: u32, h: u32, src: &[u32]) -> i32 {
        unsafe { mkp_wm_surface_blit(self.desc.surface_id, x, y, w, h, src.as_ptr(), src.len()) }
    }

    /// The next event for this window, waiting up to `timeout_ms` for one.
    pub fn poll_event(&self, timeout_ms: u32) -> Option<WmInputEvent> {
        let mut ev = WmInputEvent::default();
        if unsafe { mkp_wm_poll_event(self.desc.surface_id, &mut ev, timeout_ms) } == 1 {
            Some(ev)
        } else {
            None
        }
    }

    /// Gives the surface back: the window closes.
    pub fn destroy(self) -> i32 {
        unsafe { mkp_wm_surface_destroy(self.desc.surface_id) }
    }

    /// Shows the caller's `buf` as this surface's pixels, rows `src_pitch` bytes apart
    /// (`0x00RRGGBB`), with no copy through the CPU: the window manager's GPU compositor reads
    /// the VRAM itself. `dirty` as in `commit`. Until the next `commit` or `resize`. 0, or the
    /// image's negative error number (`-ENODEV` without a GPU compositor).
    pub fn commit_gpu(&mut self, buf: &GpuBuf, src_pitch: u32, dirty: Option<WmRect>) -> i32 {
        let d = dirty.unwrap_or_default();
        unsafe { mkp_wm_surface_commit_gpu(self.desc.surface_id, buf.handle, src_pitch, d.x.max(0) as u32, d.y.max(0) as u32, d.w, d.h) }
    }
}

// ---------------------------------------------------------------------------------------------
// The GPU
// ---------------------------------------------------------------------------------------------

/// The GPU and the screen; None without a GPU.
pub fn gpu_info() -> Option<GpuDeviceInfo> {
    let mut info = GpuDeviceInfo::default();
    if unsafe { mkp_gpu_info(&mut info) } != 0 {
        return None;
    }
    Some(info)
}

/// VRAM the calling domain holds (its buffers and its kernels' code).
pub fn gpu_domain_bytes() -> u64 {
    unsafe { mkp_gpu_domain_bytes() }
}

/// Waits up to `timeout_ms` for `fence`. 0, or a negative error number.
pub fn gpu_wait_fence(fence: u64, timeout_ms: u32) -> i32 {
    unsafe { mkp_gpu_wait_fence(fence, timeout_ms) }
}

/// The hardware channel the calling domain's GPU work runs on (its own, with its own GPU
/// address space): the image's negative error number when it has none yet (`-ENODEV`: no
/// buffer or kernel loaded).
pub fn gpu_channel_id() -> Result<u32, i32> {
    let r = unsafe { mkp_gpu_channel_id() };
    if r < 0 {
        return Err(r);
    }
    Ok(r as u32)
}

/// A zeroed VRAM buffer of the calling domain: `(handle, GPU address)`, or the image's negative
/// error number (`-ENOMEM` past the domain's quota).
pub fn gpu_alloc_raw(bytes: u64, align: u64) -> Result<(u32, u64), i32> {
    let (mut handle, mut va) = (0u32, 0u64);
    let r = unsafe { mkp_gpu_alloc(bytes, align, &mut handle, &mut va) };
    if r < 0 {
        return Err(r);
    }
    Ok((handle, va))
}

/// Frees the buffer `handle` names. 0, or a negative error number (`-EPERM`: another domain's).
pub fn gpu_free_raw(handle: u32) -> i32 {
    unsafe { mkp_gpu_free(handle) }
}

/// `src` into the buffer `handle` names, at `offset`. 0, or a negative error number.
pub fn gpu_upload_raw(handle: u32, offset: u64, src: &[u8]) -> i32 {
    unsafe { mkp_gpu_upload(handle, offset, src.as_ptr(), src.len()) }
}

/// The buffer `handle` names, from `offset`, into `dst`. 0, or a negative error number.
pub fn gpu_download_raw(handle: u32, offset: u64, dst: &mut [u8]) -> i32 {
    unsafe { mkp_gpu_download(handle, offset, dst.as_mut_ptr(), dst.len()) }
}

/// A `grid` of the kernel `pipe` names, one value per parameter slot (a buffer's GPU address,
/// which must lie in one of the caller's buffers, or a scalar's bits): its fence, or a negative
/// error number.
pub fn gpu_dispatch_raw(pipe: u32, grid: [u32; 3], params: &[u64]) -> Result<u64, i32> {
    let mut bytes = [0u8; 8 * 16];
    if params.len() > 16 {
        return Err(-22);
    }
    for (i, v) in params.iter().enumerate() {
        bytes[8 * i..8 * i + 8].copy_from_slice(&v.to_le_bytes());
    }
    let mut fence = 0u64;
    let r = unsafe { mkp_gpu_dispatch(pipe, grid[0], grid[1], grid[2], bytes.as_ptr(), 8 * params.len(), &mut fence) };
    if r < 0 {
        return Err(r);
    }
    Ok(fence)
}

/// Unloads the kernel `pipe` names. 0, or a negative error number.
pub fn gpu_unload_kernel_raw(pipe: u32) -> i32 {
    unsafe { mkp_gpu_unload_kernel(pipe) }
}

/// A VRAM buffer of the calling domain. Not given back when dropped: `free` does that (a domain
/// that ends or crashes has its buffers freed by the image).
pub struct GpuBuf {
    handle: u32,
    va: u64,
    len: u64,
}

impl GpuBuf {
    /// A zeroed buffer of `bytes`. `Err`: the image's negative error number.
    pub fn alloc(bytes: u64, align: u64) -> Result<GpuBuf, i32> {
        let (handle, va) = gpu_alloc_raw(bytes, align)?;
        Ok(GpuBuf { handle, va, len: bytes })
    }

    pub fn handle(&self) -> u32 {
        self.handle
    }

    /// Its GPU address: what a kernel's buffer parameter takes.
    pub fn gpu_va(&self) -> u64 {
        self.va
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn upload(&self, offset: u64, src: &[u8]) -> i32 {
        gpu_upload_raw(self.handle, offset, src)
    }

    pub fn download(&self, offset: u64, dst: &mut [u8]) -> i32 {
        gpu_download_raw(self.handle, offset, dst)
    }

    /// Gives the buffer back once the GPU is done with it.
    pub fn free(self) -> i32 {
        gpu_free_raw(self.handle)
    }
}

/// An MKPSASS1 kernel the calling domain loaded.
pub struct GpuKernel {
    pipe: u32,
}

impl GpuKernel {
    /// Checks and loads the container `bin`. `Err`: the image's negative error number.
    pub fn load(bin: &[u8]) -> Result<GpuKernel, i32> {
        let mut pipe = 0u32;
        let r = unsafe { mkp_gpu_load_kernel(bin.as_ptr(), bin.len(), &mut pipe) };
        if r < 0 {
            return Err(r);
        }
        Ok(GpuKernel { pipe })
    }

    pub fn pipe(&self) -> u32 {
        self.pipe
    }

    /// One `grid` of it with `params` (see `gpu_dispatch_raw`): its fence.
    pub fn dispatch(&self, grid: [u32; 3], params: &[u64]) -> Result<u64, i32> {
        gpu_dispatch_raw(self.pipe, grid, params)
    }

    pub fn unload(self) -> i32 {
        gpu_unload_kernel_raw(self.pipe)
    }
}

/// Whether the image composes the window manager's frames on the GPU (`wm_gpu_present_scene`).
pub fn wm_gpu_available() -> bool {
    unsafe { mkp_wm_gpu_available() == 1 }
}

/// Composes `ops` (with the text chrome `chrome`) on the GPU into the screen and the composited
/// frame, the rectangle `desc.dirty` of it, with the cursor of `desc` over it on the screen. 0,
/// or a negative error number (the frame was not shown: compose it on the CPU).
pub fn wm_gpu_present_scene(desc: &WmGpuFrameDesc, ops: &[WmGpuOp], chrome: &[u32]) -> i32 {
    unsafe { mkp_wm_gpu_present_scene(desc, ops.as_ptr(), ops.len(), chrome.as_ptr(), chrome.len()) }
}

/// The GPU compositor's counts; None without one.
pub fn wm_gpu_stats() -> Option<WmGpuStats> {
    let mut stats = WmGpuStats::default();
    if unsafe { mkp_wm_gpu_stats(&mut stats) } != 0 {
        return None;
    }
    Some(stats)
}

/// `HwEncCaps::kind` of NVIDIA NVENC.
pub const HWENC_KIND_NVIDIA_NVENC: u32 = 2;
/// `HwEncCaps::kind` of the RK3399's VEPU.
pub const HWENC_KIND_RK3399_VEPU: u32 = 5;
/// `HwEncCaps::kind` of Apple Silicon `AVE`.
pub const HWENC_KIND_APPLE_AVE: u32 = 7;

/// `mkp_hwenc_caps` `out_flags` bit 0: zero-copy surface encode supported.
pub const HWENC_FLAG_ZERO_COPY_SURFACE: u32 = 1 << 0;
/// `mkp_hwenc_caps` `out_flags` bit 1: Annex-B H.265/HEVC output (instead of H.264).
pub const HWENC_FLAG_HEVC: u32 = 1 << 1;

/// `hwenc_encode_surface`'s `format`: 32-bit `0x00RRGGBB` words.
pub const HWENC_FORMAT_RGBX8888: u32 = 1;
/// `hwenc_encode_surface`'s `format`: 32-bit words whose bytes in memory are B, G, R, A.
pub const HWENC_FORMAT_BGRA8888: u32 = 2;
/// `hwenc_encode_surface`'s `format`: a luma plane, then an interleaved CbCr plane.
pub const HWENC_FORMAT_NV12: u32 = 3;

/// The machine's hardware H.264 / H.265 encoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwEncCaps {
    /// `HWENC_KIND_*`.
    pub kind: u32,
    /// The encoder's name for people ("NVIDIA NVENC H.264", "Apple Silicon AVE H.265").
    pub name: String,
    pub nominal_kbps: u32,
    /// `hwenc_encode_surface` reads a surface in place, with no pixel copy through the CPU.
    pub zero_copy_surface: bool,
    /// Output bitstream is Annex-B H.265/HEVC (`VPS+SPS+PPS` before keyframes) rather than H.264.
    pub is_hevc: bool,
}

/// The image's hardware encoder; None when the machine has none, or it is down.
pub fn hwenc_caps() -> Option<HwEncCaps> {
    let (mut kind, mut kbps, mut flags, mut name) = (0u32, 0u32, 0u32, [0u8; 64]);
    if unsafe { mkp_hwenc_caps(&mut kind, &mut kbps, &mut flags, name.as_mut_ptr(), name.len()) } != 1 {
        return None;
    }
    let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    Some(HwEncCaps {
        kind,
        name: String::from_utf8_lossy(&name[..len]).into_owned(),
        nominal_kbps: kbps,
        zero_copy_surface: flags & HWENC_FLAG_ZERO_COPY_SURFACE != 0,
        is_hevc: flags & HWENC_FLAG_HEVC != 0,
    })
}

/// Room for one `w x h` access unit, whatever the encoder made of the picture.
fn hwenc_out(w: u32, h: u32, out: &mut Vec<u8>) -> Result<(), i32> {
    let pixels = (w as usize).checked_mul(h as usize).filter(|&n| n > 0).ok_or(-22)?;
    out.resize(pixels.saturating_mul(3).max(256 << 10), 0);
    Ok(())
}

fn hwenc_done(r: i64, is_key: u32, out: &mut Vec<u8>) -> Result<(bool, usize), i32> {
    if r < 0 {
        out.clear();
        return Err(r as i32);
    }
    let n = r as usize;
    out.truncate(n);
    Ok((is_key != 0, n))
}

/// Encodes one `w x h` RGBX frame (`0x00RRGGBB`) on the hardware encoder into `out` as an
/// Annex-B H.264 access unit. Returns `Ok((is_key, bytes_written))` or `Err(errno)`.
pub fn hwenc_encode_frame(rgbx: &[u32], w: u32, h: u32, force_key: bool, out: &mut Vec<u8>) -> Result<(bool, usize), i32> {
    hwenc_out(w, h, out)?;
    if rgbx.len() < w as usize * h as usize {
        out.clear();
        return Err(-22);
    }
    let mut is_key = 0u32;
    let r = unsafe { mkp_hwenc_encode_frame(rgbx.as_ptr(), w, h, u32::from(force_key), out.as_mut_ptr(), out.len(), &mut is_key) };
    hwenc_done(r, is_key, out)
}

/// Encodes the `w x h` picture in this domain's surface `handle` (rows `stride_bytes` apart,
/// pixels of `HWENC_FORMAT_*`) in place: no pixel passes through the CPU. `handle` is what
/// the machine's encoder knows a surface by (on NVIDIA a `GpuBuf` handle whose GPU work has
/// completed, holding NV12 in rows of the encoder's pitch). Returns as `hwenc_encode_frame`.
pub fn hwenc_encode_surface(handle: u64, stride_bytes: u32, format: u32, w: u32, h: u32, force_key: bool, out: &mut Vec<u8>) -> Result<(bool, usize), i32> {
    hwenc_out(w, h, out)?;
    let mut is_key = 0u32;
    let r = unsafe { mkp_hwenc_encode_surface(handle, stride_bytes, format, w, h, u32::from(force_key), out.as_mut_ptr(), out.len(), &mut is_key) };
    hwenc_done(r, is_key, out)
}

// ---------------------------------------------------------------------------------------------
// The window manager's side
// ---------------------------------------------------------------------------------------------

/// Sleeps until there is work for the window manager (a commit, a surface made or gone, input)
/// or `timeout_ms` passes; returns the work counter to pass next time.
pub fn wait_work(last_seq: u32, timeout_ms: u32) -> u32 {
    unsafe { mkp_wm_wait_work(last_seq, timeout_ms) }
}

/// The oldest event of the input queue (pointer in screen pixels).
pub fn pop_global_input() -> Option<WmInputEvent> {
    let mut ev = WmInputEvent::default();
    if unsafe { mkp_wm_pop_global_input(&mut ev) } == 1 {
        Some(ev)
    } else {
        None
    }
}

/// Puts `ev` in the queue of window `surface_id`. 0, or a negative error number.
pub fn dispatch_event(surface_id: u32, ev: &WmInputEvent) -> i32 {
    unsafe { mkp_wm_dispatch_event(surface_id, ev) }
}

/// The surfaces there are, oldest first; how many there are (`out` holds the first of them).
pub fn list_surfaces(out: &mut [u32]) -> usize {
    unsafe { mkp_wm_list_surfaces(out.as_mut_ptr(), out.len()) }
}

/// What surface `surface_id` is, without its pixels: its description and the length of its
/// title, copied into `title`. None when it is gone.
pub fn read_surface_meta(surface_id: u32, title: &mut [u8]) -> Option<(WmSurfaceDesc, usize)> {
    let mut desc = WmSurfaceDesc::default();
    let n = unsafe { mkp_wm_read_surface_front(surface_id, &mut desc, title.as_mut_ptr(), title.len(), std::ptr::null_mut(), 0) };
    if n < 0 {
        return None;
    }
    Some((desc, (n as usize).min(title.len())))
}

/// Copies the committed pixels of `surface_id` into `out` (grown to fit, never shrunk; rows
/// `width` apart). None when it is gone.
pub fn read_surface_pixels(surface_id: u32, out: &mut Vec<u32>) -> Option<WmSurfaceDesc> {
    let mut desc = WmSurfaceDesc::default();
    for _ in 0..4 {
        // The size first (no pixels are copied for an empty buffer), then the pixels.
        let need = desc.width as usize * desc.height as usize;
        if need == 0 || out.len() < need {
            let n = unsafe { mkp_wm_read_surface_front(surface_id, &mut desc, std::ptr::null_mut(), 0, std::ptr::null_mut(), 0) };
            if n < 0 {
                return None;
            }
            let need = desc.width as usize * desc.height as usize;
            if need == 0 {
                return Some(desc);
            }
            if out.len() < need {
                out.resize(need, 0);
            }
        }
        let n = unsafe { mkp_wm_read_surface_front(surface_id, &mut desc, std::ptr::null_mut(), 0, out.as_mut_ptr(), out.len()) };
        if n >= 0 {
            return Some(desc);
        }
        if n != -28 {
            return None;
        }
        // -ENOSPC: the surface grew in between; `desc` has its size now.
    }
    None
}

/// Puts the frame `pixels` (`w` x `h`, cursor-free) on the screen, the rectangle `dirty` of it,
/// with the cursor at screen pixel `(cursor_x, cursor_y)` drawn over it there only.
pub fn present_frame(pixels: &[u32], w: u32, h: u32, dirty: WmRect, cursor_x: u16, cursor_y: u16, cursor_shape: u8, cursor_visible: bool) -> i32 {
    if pixels.len() < w as usize * h as usize {
        return -22;
    }
    unsafe { mkp_wm_present_frame(pixels.as_ptr(), w, h, &dirty, cursor_x, cursor_y, cursor_shape, u8::from(cursor_visible)) }
}

/// The newest frame after `last_frame_seq`, waiting up to `timeout_ms`: its description, and
/// its pixels when `pixels` holds them all. 1: a new frame; 0: none came.
pub fn wait_frame(last_frame_seq: u64, timeout_ms: u32, meta: &mut WmFrameSnapshot, pixels: &mut [u32]) -> i32 {
    unsafe { mkp_wm_wait_frame(last_frame_seq, timeout_ms, meta, pixels.as_mut_ptr(), pixels.len()) }
}

/// Puts `ev` (pointer in screen pixels) in the window manager's input queue.
pub fn input_inject(ev: &WmInputEvent) -> i32 {
    unsafe { mkp_input_inject(ev) }
}

/// Takes up to `out.len()` events of the input device, waiting up to `timeout_ns` for one.
/// How many; a negative error number without an input device.
pub fn input_poll_events(out: &mut [EvdevEvent], timeout_ns: i64) -> i64 {
    unsafe { mkp_input_poll_events(out.as_mut_ptr(), out.len(), timeout_ns) }
}

/// Fetch and consume an event payload (UTF-8 text, IME preedit/commit, or clipboard bytes).
pub fn wm_take_event_bytes(surface_id: u32, payload_id: u32, dst: &mut [u8]) -> Result<usize, i32> {
    let r = unsafe { mkp_wm_take_event_bytes(surface_id, payload_id, dst.as_mut_ptr(), dst.len()) };
    if r < 0 { Err(r as i32) } else { Ok(r as usize) }
}

/// Write packed clipboard payload bytes into `slot` (`0` = Clipboard, `1` = PrimarySelection).
pub fn wm_clipboard_set(slot: u32, data: &[u8]) -> i32 {
    unsafe { mkp_wm_clipboard_set(slot, data.as_ptr(), data.len()) }
}

/// Focus-gated read of packed clipboard bytes for `surface_id` into `dst`.
pub fn wm_clipboard_read(slot: u32, surface_id: u32, dst: &mut [u8]) -> Result<usize, i32> {
    let r = unsafe { mkp_wm_clipboard_read(slot, surface_id, dst.as_mut_ptr(), dst.len()) };
    if r < 0 { Err(r as i32) } else { Ok(r as usize) }
}

/// Switch active international keyboard layout (`0`=US, `1`=UK, `2`=DE, `3`=FR, `4`=NL-US-Intl).
pub fn wm_set_keyboard_layout(layout_id: u32) -> i32 {
    unsafe { mkp_wm_set_keyboard_layout(layout_id) }
}

/// The OS a restart returns to (`surface::return_os`): `NONE` when there is none.
pub fn return_os() -> u32 {
    unsafe { mkp_wm_return_os() }
}

/// Restarts the machine into the OS `return_os` names: for the window manager's "Switch OS"
/// dialog, once the user confirmed it. It returns only when the machine did not restart (a
/// negative error number).
pub fn switch_os() -> i32 {
    unsafe { mkp_wm_switch_os(surface::WM_SWITCH_OS_MAGIC) }
}
