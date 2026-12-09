#![forbid(unsafe_code)]

//! 3-slot zero-copy canvas swapchain (`usage::SHARED` + `TextureShare` + `GpuSurfaceLease`)
//! with transparent `TextureReadback -> GpuCanvasBacking::CpuRgba8` fallback and
//! `preserveDrawingBuffer` handling.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use makepad_hal::types::{
    format as hal_fmt, readback, usage as hal_usage, Id as HalId, TextureCopyParams,
};
use makepad_web_types::{
    CanvasSurfaceDesc, GpuCanvasBacking, GpuCanvasSurface, GpuError, GpuSurfaceLease,
    GpuSurfaceRelease,
};

use crate::hal_session::HalSession;
use crate::texture::{map_texture_format, zero_subresource_bytes};

const RING_SLOTS: usize = 3;

struct SlotLease {
    in_use: Arc<AtomicBool>,
    width: u32,
    height: u32,
    cpu_rgba: Option<Arc<Vec<u8>>>,
}

impl GpuSurfaceRelease for SlotLease {
    fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.cpu_rgba
            .as_ref()
            .map(|px| (self.width, self.height, (**px).clone()))
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        self.in_use.store(false, Ordering::Release);
    }
}

struct SwapchainSlot {
    color_tex: HalId,
    shared_handle: u64,
    in_use: Arc<AtomicBool>,
}

/// One canvas surface backed by a 3-slot HAL texture ring and optional depth/stencil attachment.
pub struct CanvasSwapchain {
    pub desc: CanvasSurfaceDesc,
    pub hal_color_format: u32,
    pub hal_depth_format: Option<u32>,
    slots: [SwapchainSlot; RING_SLOTS],
    draw_slot: usize,
    pub depth_tex: Option<HalId>,
    pub needs_clear: bool,
    pub vram_bytes: u64,
    frame_counter: u64,
}

impl CanvasSwapchain {
    pub fn create(session: &mut HalSession, desc: CanvasSurfaceDesc) -> Result<Self, GpuError> {
        let w = desc.width.max(1);
        let h = desc.height.max(1);
        let color_fmt = map_texture_format(desc.format)?;
        let depth_fmt = if desc.stencil {
            Some(hal_fmt::DEPTH24_STENCIL8)
        } else if desc.depth {
            Some(hal_fmt::DEPTH32F)
        } else {
            None
        };
        let (slots, depth_tex, vram_bytes) =
            alloc_ring(session, w, h, color_fmt, depth_fmt)?;
        Ok(Self {
            desc: CanvasSurfaceDesc {
                width: w,
                height: h,
                ..desc
            },
            hal_color_format: color_fmt,
            hal_depth_format: depth_fmt,
            slots,
            draw_slot: 0,
            depth_tex,
            needs_clear: true,
            vram_bytes,
            frame_counter: 0,
        })
    }

    pub fn active_color_tex(&self) -> HalId {
        self.slots[self.draw_slot].color_tex
    }

    pub fn resize(
        &mut self,
        session: &mut HalSession,
        width: u32,
        height: u32,
    ) -> Result<(u64, u64), GpuError> {
        let w = width.max(1);
        let h = height.max(1);
        let old_bytes = self.vram_bytes;
        self.destroy_resources(session);
        let (slots, depth_tex, new_bytes) =
            alloc_ring(session, w, h, self.hal_color_format, self.hal_depth_format)?;
        self.desc.width = w;
        self.desc.height = h;
        self.slots = slots;
        self.draw_slot = 0;
        self.depth_tex = depth_tex;
        self.needs_clear = true;
        self.vram_bytes = new_bytes;
        Ok((old_bytes, new_bytes))
    }

    pub fn destroy_resources(&mut self, session: &mut HalSession) {
        for slot in &self.slots {
            if !slot.color_tex.is_none() {
                session.destroy_texture(slot.color_tex);
            }
        }
        if let Some(d) = self.depth_tex.take() {
            session.destroy_texture(d);
        }
        session.flush();
    }

    fn pick_free_slot(&self, exclude: usize) -> usize {
        for step in 1..=RING_SLOTS {
            let idx = (exclude + step) % RING_SLOTS;
            if idx != exclude && !self.slots[idx].in_use.load(Ordering::Acquire) {
                return idx;
            }
        }
        (exclude + 1) % RING_SLOTS
    }

    /// Presents the current draw slot to the browser compositor.
    pub fn present(&mut self, session: &mut HalSession) -> Result<GpuCanvasSurface, GpuError> {
        self.frame_counter += 1;
        let frame_id = self.frame_counter;
        let w = self.desc.width;
        let h = self.desc.height;
        let active = self.draw_slot;
        let active_tex = self.slots[active].color_tex;
        let active_handle = self.slots[active].shared_handle;

        // Zero-copy native shared texture path (Metal IOSurface / Vulkan / DXGI)
        if active_handle != 0 && !session.is_headless() {
            if self.desc.preserve_drawing_buffer {
                let present_idx = self.pick_free_slot(active);
                let dst_tex = self.slots[present_idx].color_tex;
                let dst_handle = self.slots[present_idx].shared_handle;
                if dst_handle != 0 {
                    session.copy_texture(
                        active_tex,
                        dst_tex,
                        TextureCopyParams {
                            src_mip: 0,
                            src_layer: 0,
                            src_origin: [0, 0, 0],
                            dst_mip: 0,
                            dst_layer: 0,
                            dst_origin: [0, 0, 0],
                            extent: [w, h, 1],
                        },
                    );
                    session.flush();
                    self.slots[present_idx].in_use.store(true, Ordering::Release);
                    let lease = GpuSurfaceLease::new(Arc::new(SlotLease {
                        in_use: Arc::clone(&self.slots[present_idx].in_use),
                        width: w,
                        height: h,
                        cpu_rgba: None,
                    }));
                    self.needs_clear = false;
                    return Ok(GpuCanvasSurface {
                        frame_id,
                        width: w,
                        height: h,
                        backing: GpuCanvasBacking::SharedNative {
                            handle: dst_handle,
                            flip_y: false,
                        },
                        lease: Some(lease),
                    });
                }
            } else {
                self.slots[active].in_use.store(true, Ordering::Release);
                let lease = GpuSurfaceLease::new(Arc::new(SlotLease {
                    in_use: Arc::clone(&self.slots[active].in_use),
                    width: w,
                    height: h,
                    cpu_rgba: None,
                }));
                self.draw_slot = self.pick_free_slot(active);
                self.needs_clear = true;
                return Ok(GpuCanvasSurface {
                    frame_id,
                    width: w,
                    height: h,
                    backing: GpuCanvasBacking::SharedNative {
                        handle: active_handle,
                        flip_y: false,
                    },
                    lease: Some(lease),
                });
            }
        }

        // Transparent CPU RGBA8 fallback (Headless / GLES without native sharing)
        let rgba = self.readback_rgba8(session, [0, 0, w, h])?;
        let pixels = Arc::new(rgba);
        self.slots[active].in_use.store(true, Ordering::Release);
        let lease = GpuSurfaceLease::new(Arc::new(SlotLease {
            in_use: Arc::clone(&self.slots[active].in_use),
            width: w,
            height: h,
            cpu_rgba: Some(Arc::clone(&pixels)),
        }));
        if !self.desc.preserve_drawing_buffer {
            self.draw_slot = self.pick_free_slot(active);
            self.needs_clear = true;
        }
        Ok(GpuCanvasSurface {
            frame_id,
            width: w,
            height: h,
            backing: GpuCanvasBacking::CpuRgba8 {
                pixels,
                flip_y: false,
            },
            lease: Some(lease),
        })
    }

    pub fn readback_rgba8(
        &self,
        session: &mut HalSession,
        rect: [u32; 4],
    ) -> Result<Vec<u8>, GpuError> {
        let [x, y, rw, rh] = rect;
        if rw == 0 || rh == 0 || x + rw > self.desc.width || y + rh > self.desc.height {
            return Err(GpuError::Validation(
                "canvas readback rect out of bounds".into(),
            ));
        }
        let (status, bytes) = session.readback_texture(self.active_color_tex(), rect)?;
        if status == readback::NO_RASTER {
            return Ok(vec![0u8; (rw as usize) * (rh as usize) * 4]);
        }
        if status != readback::OK && status != readback::NATIVE {
            return Err(GpuError::Validation(format!(
                "canvas readback failed (status {status})"
            )));
        }
        let mut out = bytes;
        // Metal/Vulkan readback::OK returns RGBA8; readback::NATIVE on BGRA8 needs R/B swap.
        if status == readback::NATIVE && self.hal_color_format == hal_fmt::BGRA8 {
            for px in out.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        Ok(out)
    }
}

fn alloc_ring(
    session: &mut HalSession,
    w: u32,
    h: u32,
    color_fmt: u32,
    depth_fmt: Option<u32>,
) -> Result<([SwapchainSlot; RING_SLOTS], Option<HalId>, u64), GpuError> {
    let color_usage = if session.is_headless() {
        hal_usage::RENDER_TARGET | hal_usage::SAMPLED
    } else {
        hal_usage::RENDER_TARGET | hal_usage::SAMPLED | hal_usage::SHARED
    };
    let zero_color = zero_subresource_bytes(color_fmt, w, h)?;
    let mut slots_vec = Vec::with_capacity(RING_SLOTS);
    let mut total_bytes = 0u64;
    for _ in 0..RING_SLOTS {
        let tex = session.create_texture(color_usage, color_fmt, w, h, 1, 1);
        session.update_texture(tex, 0, [0, 0, w, h], 0, &zero_color);
        total_bytes += hal_fmt::level_bytes(color_fmt, w, h);
        let handle = session.share_texture(tex).unwrap_or(0);
        slots_vec.push(SwapchainSlot {
            color_tex: tex,
            shared_handle: handle,
            in_use: Arc::new(AtomicBool::new(false)),
        });
    }
    let depth_tex = if let Some(dfmt) = depth_fmt {
        let dtex = session.create_texture(hal_usage::RENDER_TARGET | hal_usage::SAMPLED, dfmt, w, h, 1, 1);
        total_bytes += hal_fmt::level_bytes(dfmt, w, h);
        Some(dtex)
    } else {
        None
    };
    session.flush();
    let slots: [SwapchainSlot; RING_SLOTS] = slots_vec
        .try_into()
        .unwrap_or_else(|_| unreachable!("exactly RING_SLOTS allocated"));
    Ok((slots, depth_tex, total_bytes))
}
