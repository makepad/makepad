//! Pixels back from the GPU: `TextureReadback`, `Snapshot` (events when the command
//! buffer that holds the copy completes, ordered after the frames in the same batch), and the
//! host's synchronous window read. Moved from os/apple/metal.rs (`encode_texture_readback`,
//! `encode_render_texture_captures`, the pick readback in metal_pick.rs).

use super::device::Done;
use super::resources::*;
use super::{Metal, Win};
use crate::backend::Pixels;
use crate::session::{Session, HOST};
use crate::types::*;
use makepad_apple_sys::*;
use std::sync::Mutex;

/// 8-bit colour comes back as RGBA8 rows; any other texel layout as it is.
fn finish_rows(fmt: u32, bytes: &mut Vec<u8>) -> u32 {
    match fmt {
        format::BGRA8 => {
            for px in bytes.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
            readback::OK
        }
        format::RGBA8 => readback::OK,
        _ => readback::NATIVE,
    }
}

/// The tightly packed rows of a plane of the staging buffer.
fn unpack(staging: ObjcId, plane: &Plane) -> Option<Vec<u8>> {
    // SAFETY: `staging` is a live shared-storage MTLBuffer the completion handler retains
    let (src, length): (*const u8, u64) = unsafe { (msg_send![staging, contents], msg_send![staging, length]) };
    // the plane's last row must end inside the buffer
    let end = plane.rows.checked_sub(1).map_or(Some(0), |last| {
        last.checked_mul(plane.stride)?.checked_add(plane.offset)?.checked_add(plane.row)
    })?;
    if src.is_null() || plane.row > plane.stride || end > length {
        return None;
    }
    let mut out = Vec::with_capacity(usize::try_from(plane.row.checked_mul(plane.rows)?).ok()?);
    for r in 0..plane.rows {
        // SAFETY: row `r` starts at `offset + r * stride` and its `row` bytes end at or before
        // `end`, which lies within the buffer's `length` bytes (checked above)
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(src.add((plane.offset + r * plane.stride) as usize), plane.row as usize) });
    }
    Some(out)
}

/// One blit of a readback into the staging buffer: `rows` rows of `row` bytes, `stride` apart
/// from `offset`; `option` the `MTLBlitOption` that picks a depth-stencil texture's plane.
struct Plane {
    option: u64,
    row: u64,
    rows: u64,
    stride: u64,
    offset: u64,
}

/// The planes a `w` x `h` readback of `fmt` blits. Metal keeps both depth-stencil formats as
/// Depth32Float_Stencil8, whose f32 depth and u8 stencil blit apart.
fn planes(fmt: u32, w: u32, h: u32) -> Vec<Plane> {
    let shapes = if format::has_stencil(fmt) {
        vec![(BLIT_DEPTH_FROM_DEPTH_STENCIL, w as u64 * 4, h as u64), (BLIT_STENCIL_FROM_DEPTH_STENCIL, w as u64, h as u64)]
    } else {
        let (row, rows) = row_layout(fmt, w, h);
        vec![(0, row, rows)]
    };
    let mut offset = 0;
    shapes.into_iter().map(|(option, row, rows)| {
        let stride = (row + 255) & !255;
        let plane = Plane { option, row, rows, stride, offset };
        offset += stride * rows;
        plane
    }).collect()
}

/// Depth32Float_Stencil8's planes as texels of `fmt`: DEPTH24_STENCIL8 24-bit unorm depth in the
/// low bits under the stencil byte, DEPTH32F_STENCIL8 its f32 depth and stencil byte.
fn pack_depth_stencil(fmt: u32, depth: &[u8], stencil: &[u8]) -> Option<Vec<u8>> {
    if fmt != format::DEPTH24_STENCIL8 {
        return format::join_depth_stencil(fmt, depth, stencil);
    }
    Some(depth.chunks_exact(4).zip(stencil).flat_map(|(d, &s)| {
        let d = f32::from_le_bytes([d[0], d[1], d[2], d[3]]).clamp(0.0, 1.0);
        ((d * 16_777_215.0).round() as u32 | (u32::from(s) << 24)).to_le_bytes()
    }).collect())
}

impl Metal {
    /// Window transitions keep a GPU texture, so no pixel payload or CPU round trip is needed.
    pub(super) fn copy_window(&mut self, s: &mut Session, window: Id, texture: Id, req: u32) {
        let sid = s.id;
        let (owner, physical) = self.window_key(sid, window);
        let source = self.retained_window(owner, physical);
        let destination = self.tex.get(sid, texture.index).filter(|t| t.gen == texture.gen);
        let Some((source, destination)) = source.zip(destination) else {
            s.events.readback(req, readback::FAILED, [0; 4], None);
            return;
        };
        let (width, height) = (source.w, source.h);
        let valid = s.textures.get(sid, texture).is_ok_and(|t| t.val.w == width && t.val.h == height && t.val.format == format::BGRA8);
        if !valid {
            s.events.readback(req, readback::FAILED, [0; 4], None);
            return;
        }
        let source = source.tex.obj.clone();
        let destination = destination.obj.clone();
        let (cb, _) = self.ensure_batch();
        self.flush_uploads();
        unsafe {
            let encoder: ObjcId = msg_send![cb, blitCommandEncoder];
            let origin = MTLOrigin { x: 0, y: 0, z: 0 };
            let size = MTLSize { width: width as u64, height: height as u64, depth: 1 };
            let _: () = msg_send![encoder, copyFromTexture: source.as_id() sourceSlice: 0u64 sourceLevel: 0u64 sourceOrigin: origin sourceSize: size toTexture: destination.as_id() destinationSlice: 0u64 destinationLevel: 0u64 destinationOrigin: origin];
            let _: () = msg_send![encoder, endEncoding];
        }
        let mailbox = self.dev.mailbox.clone();
        let incarnation = s.font_frames.clone();
        let resources = Mutex::new(Some((source, destination)));
        unsafe {
            let _: () = msg_send![cb, addCompletedHandler: &objc_block!(move |cb: ObjcId| {
                if resources.lock().unwrap_or_else(|e| e.into_inner()).take().is_some() {
                    let status: u64 = unsafe { msg_send![cb, status] };
                    mailbox.push(Done::Readback { sid, incarnation: incarnation.clone(), req, status: if status == 4 { readback::OK } else { readback::FAILED }, rect: [0, 0, width, height], lease: None });
                }
            })];
        }
    }

    /// Encodes a copy of `rect` of the texture into a staging buffer on the batch's command
    /// buffer; `finish(status, bytes)` runs when that buffer completes (on a Metal thread).
    fn queue_copy(&mut self, tex: ObjcId, fmt: u32, rect: [u32; 4], finish: impl FnOnce(u32, Vec<u8>) + Send + 'static) {
        let [x, y, w, h] = rect;
        let planes = planes(fmt, w, h);
        let length = planes.iter().map(|p| p.stride * p.rows).sum();
        let Some(staging) = self.dev.pool_buffer(crate::ledger::Pool::Staging, length) else {
            finish(readback::FAILED, Vec::new());
            return;
        };
        let (cb, _) = self.ensure_batch();
        self.flush_uploads();
        unsafe {
            let blit: ObjcId = msg_send![cb, blitCommandEncoder];
            let origin = MTLOrigin { x: x as u64, y: y as u64, z: 0 };
            let size = MTLSize { width: w as u64, height: h as u64, depth: 1 };
            for p in &planes {
                let image = p.stride * p.rows;
                let _: () = msg_send![blit, copyFromTexture: tex sourceSlice: 0u64 sourceLevel: 0u64 sourceOrigin: origin sourceSize: size toBuffer: staging.as_id() destinationOffset: p.offset destinationBytesPerRow: p.stride destinationBytesPerImage: image options: p.option];
            }
            let _: () = msg_send![blit, endEncoding];
        }
        // callback-owned: the UI never takes it. Both the source allocation and the staging
        // buffer are retained through completion.
        let source = RcObjcId::from_unowned(NonNull::new(tex).expect("texture"));
        let capture = Mutex::new(Some((source, staging, finish)));
        let () = unsafe {
            msg_send![cb, addCompletedHandler: &objc_block!(move |cb: ObjcId| {
                if let Some((_source, staging, finish)) = capture.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let status: u64 = unsafe { msg_send![cb, status] };
                    // MTLCommandBufferStatusCompleted
                    let bytes = (status == 4).then(|| match &planes[..] {
                        [depth, stencil] => pack_depth_stencil(fmt, &unpack(staging.as_id(), depth)?, &unpack(staging.as_id(), stencil)?),
                        [plane] => unpack(staging.as_id(), plane),
                        _ => None,
                    }).flatten();
                    match bytes {
                        Some(mut bytes) => {
                            let status = finish_rows(fmt, &mut bytes);
                            finish(status, bytes)
                        }
                        None => finish(readback::FAILED, Vec::new()),
                    }
                }
            })]
        };
    }

    /// Frame capture: every level and layer of a texture's storage, copied on the batch's command
    /// buffer after the uploads and frames before it (see `Gpu::capture_texture`). Depth formats
    /// are not blitted to buffers here: `None`.
    pub(super) fn capture_texture_storage(&mut self, s: &mut Session, id: Id, done: Box<dyn FnOnce(Option<Vec<u8>>) + Send>) {
        let sid = s.id;
        let Ok(entry) = s.textures.get(sid, id) else { return done(None) };
        let t = entry.val.clone();
        let tex = match t.lent {
            Some(l) => self.tex.get(l.child, l.tex.index).filter(|x| x.gen == l.tex.gen),
            None => self.tex.get(sid, id.index).filter(|x| x.gen == id.gen),
        };
        let Some(tex) = tex.map(|x| x.obj.clone()) else { return done(None) };
        if format::is_depth(t.format) {
            return done(None);
        }
        // (level, layer, w, h, stride, row, rows, offset) of every region, in the output's order
        let mut regions = Vec::new();
        let mut length = 0u64;
        for level in 0..t.mips.max(1) {
            let (w, h) = ((t.w >> level).max(1), (t.h >> level).max(1));
            let (row, rows) = row_layout(t.format, w, h);
            let stride = (row + 255) & !255;
            for layer in 0..t.depth.max(1) {
                regions.push((level, layer, w, h, stride, row, rows, length));
                length += stride * rows;
            }
        }
        let Some(staging) = self.dev.pool_buffer(crate::ledger::Pool::Staging, length.max(16)) else { return done(None) };
        let (cb, _) = self.ensure_batch();
        self.flush_uploads();
        unsafe {
            let blit: ObjcId = msg_send![cb, blitCommandEncoder];
            for &(level, layer, w, h, stride, _, rows, offset) in &regions {
                let (slice, z) = if t.is_volume() { (0, u64::from(layer)) } else { (u64::from(layer), 0) };
                let origin = MTLOrigin { x: 0, y: 0, z };
                let size = MTLSize { width: w as u64, height: h as u64, depth: 1 };
                let _: () = msg_send![blit, copyFromTexture: tex.as_id() sourceSlice: slice sourceLevel: level as u64 sourceOrigin: origin sourceSize: size toBuffer: staging.as_id() destinationOffset: offset destinationBytesPerRow: stride destinationBytesPerImage: stride * rows];
            }
            let _: () = msg_send![blit, endEncoding];
        }
        let capture = Mutex::new(Some((tex, staging, done)));
        let () = unsafe {
            msg_send![cb, addCompletedHandler: &objc_block!(move |cb: ObjcId| {
                if let Some((_tex, staging, done)) = capture.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let status: u64 = unsafe { msg_send![cb, status] };
                    if status != 4 {
                        return done(None);
                    }
                    let mut out = Vec::new();
                    for &(_, _, _, _, stride, row, rows, offset) in &regions {
                        let src: *const u8 = unsafe { msg_send![staging.as_id(), contents] };
                        if src.is_null() {
                            return done(None);
                        }
                        for r in 0..rows {
                            // SAFETY: the region holds `rows` rows of `stride` bytes at `offset`
                            out.extend_from_slice(unsafe { std::slice::from_raw_parts(src.add((offset + r * stride) as usize), row as usize) });
                        }
                    }
                    done(Some(out))
                }
            })]
        };
    }

    /// `rect` clamped to a `w` x `h` texture; `None` when nothing is left.
    fn clamp(rect: [u32; 4], w: u32, h: u32) -> Option<[u32; 4]> {
        let [x, y, rw, rh] = rect;
        if x >= w || y >= h || rw == 0 || rh == 0 {
            return None;
        }
        Some([x, y, rw.min(w - x), rh.min(h - y)])
    }

    pub(super) fn readback_texture(&mut self, s: &mut Session, id: Id, req: u32, rect: [u32; 4]) {
        let sid = s.id;
        if self.pick_pending.contains(&(sid, id)) {
            s.events.readback(req, readback::INCOMPLETE, rect, None);
            return;
        }
        let (Some(tex), Ok(entry)) = (self.tex.get(sid, id.index).filter(|t| t.gen == id.gen), s.textures.get(sid, id)) else {
            // the storage was given back, or it is an import without one
            s.events.readback(req, readback::FAILED, rect, None);
            return;
        };
        let t = entry.val.clone();
        let Some(rect) = Self::clamp(rect, t.w, t.h).filter(|_| !format::is_block(t.format)) else {
            s.bad();
            s.events.readback(req, readback::FAILED, rect, None);
            return;
        };
        let (obj, fmt) = (tex.obj.as_id(), t.format);
        let mailbox = self.dev.mailbox.clone();
        let incarnation = s.font_frames.clone();
        self.queue_copy(obj, fmt, rect, move |status, pixels| mailbox.push(Done::Readback { sid, incarnation: incarnation.clone(), req, status, rect, lease: (!pixels.is_empty()).then(|| crate::lease::Lease::from_vec(pixels, 0)) }));
    }

    pub(super) fn readback_window(&mut self, s: &mut Session, window: Id, req: u32) {
        let sid = s.id;
        let (owner, physical) = self.window_key(sid, window);
        let source = if sid != HOST && owner == HOST {
            if let Some(overlay) = self.overlays.get(&physical) {
                // Both panels and window layers keep the borrower's full frame in the base.
                overlay.base.as_ref()
            } else {
                self.win.get(owner, physical.index).filter(|w| w.gen == physical.gen)
                    .or_else(|| self.restores.get(&physical))
            }
        } else {
            self.retained_window(owner, physical)
        };
        let Some(win) = source else {
            // a real window that keeps no frames has nothing to read; otherwise no frame has been
            // drawn into the window yet
            let status = if self.shell.is_some() && !self.retain { readback::NO_RASTER } else { readback::FAILED };
            s.events.readback(req, status, [0; 4], None);
            return;
        };
        let (obj, rect) = (win.tex.obj.as_id(), [0, 0, win.w, win.h]);
        let mailbox = self.dev.mailbox.clone();
        let incarnation = s.font_frames.clone();
        self.queue_copy(obj, format::BGRA8, rect, move |status, pixels| mailbox.push(Done::Readback { sid, incarnation: incarnation.clone(), req, status, rect, lease: (!pixels.is_empty()).then(|| crate::lease::Lease::from_vec(pixels, 0)) }));
    }

    /// The window's pixels now, for the host: waits for the GPU. Only the host's thread calls it.
    pub(super) fn read_window(&self, win: &Win) -> Option<Pixels> {
        let (w, h) = (win.w, win.h);
        let (row, rows) = row_layout(format::BGRA8, w, h);
        let stride = (row + 255) & !255;
        let length = stride * rows;
        let staging = self.dev.pool_buffer(crate::ledger::Pool::Staging, length)?;
        unsafe {
            let cb: ObjcId = msg_send![self.dev.queue, commandBuffer];
            let blit: ObjcId = msg_send![cb, blitCommandEncoder];
            let size = MTLSize { width: w as u64, height: h as u64, depth: 1 };
            let origin = MTLOrigin { x: 0, y: 0, z: 0 };
            let _: () = msg_send![blit, copyFromTexture: win.tex.obj.as_id() sourceSlice: 0u64 sourceLevel: 0u64 sourceOrigin: origin sourceSize: size toBuffer: staging.as_id() destinationOffset: 0u64 destinationBytesPerRow: stride destinationBytesPerImage: length];
            let _: () = msg_send![blit, endEncoding];
            let _: () = msg_send![cb, commit];
            let _: () = msg_send![cb, waitUntilCompleted];
        }
        let mut rgba = unpack(staging.as_id(), &Plane { option: 0, row, rows, stride, offset: 0 })?;
        finish_rows(format::BGRA8, &mut rgba);
        Some(Pixels { w, h, rgba })
    }
}
