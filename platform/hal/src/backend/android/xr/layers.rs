//! Compositor attachments follow the accepted stereo image, including on missed
//! display deadlines. A layer becomes visible only after a successful release.
use super::*;
use crate::xr_layers::{eye_extent, focus_depth, Quad, MAX_XR_QUADS};

relax_api::option_layouts! {
    ([f32; 2], XrPosef),
    XrCompositionLayerQuad,
    [XrCompositionLayerDepthInfoKHR; 2],
    [XrCompositionLayerSpaceWarpInfoFB; 2],
}

const FOCUS_PLANES: [f32; 2] = [0.1, 100.];

fn extent(image: &Image) -> Option<[u32; 2]> {
    eye_extent(image.desc.w, image.desc.h, image.desc.depth)
}

fn pose([x, y, z, qx, qy, qz, qw]: [f32; 7]) -> XrPosef {
    XrPosef {
        position: makepad_math::Vec3f { x, y, z },
        orientation: makepad_math::Quat { x: qx, y: qy, z: qz, w: qw },
    }
}

struct QuadSlot {
    chain: Chain,
    shown: Option<Quad>,
}

struct DepthChain {
    chain: Chain,
    format: vk::Format,
    focus: Option<f32>,
}

impl DepthChain {
    fn new(rt: &Runtime, dev: &Arc<Device>, session: XrSession, size: [u32; 2], format: vk::Format) -> Result<Self, String> {
        let usage = XrSwapchainUsageFlags::SAMPLED | XrSwapchainUsageFlags::DEPTH_STENCIL_ATTACHMENT | XrSwapchainUsageFlags::TRANSFER_DST;
        let chain = Chain::new_with(&rt.xr, dev, session, format, size, 2, XrSwapchainCreateFlags(0), false, Some(usage), false)?;
        Ok(Self { chain, format, focus: None })
    }

    fn clear(&mut self, xr: &LibOpenXr, dev: &Device, metres: f32) -> Result<(), String> {
        let depth = focus_depth(metres, FOCUS_PLANES);
        if self.focus == Some(depth) { return Ok(()); }
        self.focus = None;
        self.chain.write(xr, dev, None, |dev, cb, dst| {
            let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::DEPTH).level_count(1).layer_count(2);
            // SAFETY: Chain::write owns this two-layer depth image in TRANSFER_DST_OPTIMAL.
            unsafe { dev.raw.cmd_clear_depth_stencil_image(cb, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &vk::ClearDepthStencilValue { depth, stencil: 0 }, &[range]); }
        })?;
        self.focus = Some(depth);
        Ok(())
    }
}

impl Chain {
    fn copy_stereo(&mut self, xr: &LibOpenXr, dev: &Device, image: &Arc<Image>) -> Result<(), String> {
        let size = self.size;
        self.write(xr, dev, Some(image.clone()), |dev, cb, dst| copy_frame(dev, cb, image, dst, size, 2, None))
    }
}

struct MotionVectorChain {
    motion: Chain,
    depth: DepthChain,
}

impl MotionVectorChain {
    fn new(rt: &Runtime, dev: &Arc<Device>, session: XrSession) -> Result<Self, String> {
        let usage = XrSwapchainUsageFlags::SAMPLED | XrSwapchainUsageFlags::COLOR_ATTACHMENT | XrSwapchainUsageFlags::TRANSFER_DST;
        let mut motion = Chain::new_with(&rt.xr, dev, session, vk::Format::R16G16B16A16_SFLOAT, rt.warp, 2,
            XrSwapchainCreateFlags(0), false, Some(usage), false)?;
        match DepthChain::new(rt, dev, session, rt.warp, vk::Format::D32_SFLOAT) {
            Ok(depth) => Ok(Self { motion, depth }),
            Err(e) => { motion.destroy(&rt.xr, dev); Err(e) }
        }
    }
}

pub(super) struct Compositor {
    quads: [Option<QuadSlot>; MAX_XR_QUADS],
    d32: bool,
    depth: Option<DepthChain>,
    planes: Option<[f32; 2]>,
    warp: Option<MotionVectorChain>,
    warp_frame: Option<([f32; 2], XrPosef)>,
}

impl Compositor {
    pub(super) fn new(rt: &Runtime, formats: &[i64]) -> Self {
        let supported = |f: vk::Format| formats.contains(&i64::from(f.as_raw()));
        let d32 = supported(vk::Format::D32_SFLOAT);
        let pack = |[w, h]: [u32; 2]| if w > 0 && h > 0 { ((w as u64) << 32) | h as u64 } else { 0 };
        let limit = [rt.graphics.max_swapchain_image_width, rt.graphics.max_swapchain_image_height];
        QUAD_LIMIT.store(pack(limit), Ordering::Release);
        let warp = d32 && supported(vk::Format::R16G16B16A16_SFLOAT) && rt.warp[0] <= limit[0] && rt.warp[1] <= limit[1];
        WARP_SIZE.store(if warp { pack(rt.warp) } else { 0 }, Ordering::Release);
        Self { quads: Default::default(), d32, depth: None, planes: None, warp: None, warp_frame: None }
    }

    pub(super) fn update(&mut self, rt: &Runtime, dev: &Arc<Device>, session: XrSession, inputs: Option<XrImages>,
        focus: f32, size: [u32; 2], format: vk::Format, blit: bool) {
        let frame = inputs.as_ref();
        self.planes = None;
        self.warp_frame = None;
        if rt.depth {
            let real = frame.filter(|f| self.d32 && f.depth.as_ref().and_then(|i| extent(i)) == Some(size));
            if let Some(f) = real {
                match self.write_depth(rt, dev, session, size, f.depth.as_ref(), focus) {
                    Ok(()) => self.planes = Some(f.layers.planes),
                    Err(e) => log(&format!("projection depth: {e}")),
                }
            }
            if self.planes.is_none() && focus > 0. {
                match self.write_depth(rt, dev, session, size, None, focus) {
                    Ok(()) => self.planes = Some(FOCUS_PLANES),
                    Err(e) => log(&format!("projection focus: {e}")),
                }
            }
        }
        if let Some(f) = frame.filter(|_| layer_extent(true) != 0) {
            if let (Some(motion), Some(depth)) = (&f.motion, &f.warp_depth) {
                if extent(motion) == Some(rt.warp) && extent(depth) == Some(rt.warp) {
                    if self.warp.is_none() {
                        match MotionVectorChain::new(rt, dev, session) {
                            Ok(warp) => self.warp = Some(warp),
                            Err(e) => {
                                WARP_SIZE.store(0, Ordering::Release);
                                log(&format!("SpaceWarp unavailable: {e}"));
                            }
                        }
                    }
                    if let Some(warp) = &mut self.warp {
                        match warp.motion.copy_stereo(&rt.xr, dev, motion)
                            .and_then(|_| warp.depth.chain.copy_stereo(&rt.xr, dev, depth)) {
                            Ok(()) => self.warp_frame = Some((f.layers.warp_planes, pose(f.layers.delta_pose))),
                            Err(e) => log(&format!("SpaceWarp images: {e}")),
                        }
                    }
                }
            }
        }
        for (i, slot) in self.quads.iter_mut().enumerate() {
            let Some((q, src)) = frame.and_then(|f| Some((f.layers.quads[i], f.quads[i].as_ref()?))) else {
                if let Some(old) = slot { old.shown = None; }
                continue;
            };
            let pixels = [src.desc.w, src.desc.h];
            if pixels[0] > rt.graphics.max_swapchain_image_width || pixels[1] > rt.graphics.max_swapchain_image_height {
                if let Some(old) = slot { old.shown = None; }
                continue;
            }
            if slot.as_ref().is_none_or(|old| old.chain.size != pixels) {
                if let Some(mut old) = slot.take() { old.chain.destroy(&rt.xr, dev); }
                match Chain::new(&rt.xr, dev, session, format, pixels, 1, XrSwapchainCreateFlags(0), blit) {
                    Ok(chain) => *slot = Some(QuadSlot { chain, shown: None }),
                    Err(e) => { log(&format!("quad {i}: {e}")); continue; }
                }
            }
            let Some(slot) = slot else { continue };
            if slot.shown.is_none_or(|old| old.revision != q.revision || old.texture != q.texture) {
                let copied = slot.chain.staging_for(dev, src).and_then(|stage| {
                    slot.chain.write(&rt.xr, dev, Some(src.clone()), |dev, cb, dst| copy_frame(dev, cb, src, dst, pixels, 1, stage.as_deref()))
                });
                if let Err(e) = copied { slot.shown = None; log(&format!("quad {i}: {e}")); continue; }
            }
            slot.shown = Some(q);
        }
    }

    fn write_depth(&mut self, rt: &Runtime, dev: &Arc<Device>, session: XrSession, size: [u32; 2], image: Option<&Arc<Image>>, focus: f32) -> Result<(), String> {
        if self.depth.as_ref().is_none_or(|d| d.chain.size != size || (image.is_some() && d.format != vk::Format::D32_SFLOAT)) {
            let format = if self.d32 { vk::Format::D32_SFLOAT } else { vk::Format::D16_UNORM };
            let depth = DepthChain::new(rt, dev, session, size, format).or_else(|e| {
                if format == vk::Format::D16_UNORM { return Err(e); }
                self.d32 = false;
                DepthChain::new(rt, dev, session, size, vk::Format::D16_UNORM)
            })?;
            if let Some(mut old) = self.depth.replace(depth) { old.chain.destroy(&rt.xr, dev); }
        }
        let d = self.depth.as_mut().expect("depth chain created");
        if let Some(src) = image {
            if d.format != vk::Format::D32_SFLOAT { return Err("D32 copy unavailable".into()); }
            d.focus = None;
            d.chain.copy_stereo(&rt.xr, dev, src)
        } else {
            d.clear(&rt.xr, dev, focus)
        }
    }

    pub(super) fn depth_infos(&self) -> Option<[XrCompositionLayerDepthInfoKHR; 2]> {
        let [near_z, far_z] = self.planes?;
        let chain = &self.depth.as_ref()?.chain;
        Some([0, 1].map(|eye| XrCompositionLayerDepthInfoKHR {
            ty: XrStructureType::COMPOSITION_LAYER_DEPTH_INFO_KHR, next: ptr::null(),
            sub_image: chain.sub_image(eye), min_depth: 0., max_depth: 1., near_z, far_z,
        }))
    }

    pub(super) fn warp_infos(&self) -> Option<[XrCompositionLayerSpaceWarpInfoFB; 2]> {
        let ([near_z, far_z], app_space_delta_pose) = self.warp_frame?;
        let warp = self.warp.as_ref()?;
        Some([0, 1].map(|eye| XrCompositionLayerSpaceWarpInfoFB {
            ty: XrStructureType::COMPOSITION_LAYER_SPACE_WARP_INFO_FB, next: ptr::null(), layer_flags: 0,
            motion_vector_sub_image: warp.motion.sub_image(eye), app_space_delta_pose,
            depth_sub_image: warp.depth.chain.sub_image(eye), min_depth: 0., max_depth: 1., near_z, far_z,
        }))
    }

    pub(super) fn quad_layers(&self, space: XrSpace) -> [Option<XrCompositionLayerQuad>; MAX_XR_QUADS] {
        std::array::from_fn(|i| {
            let slot = self.quads[i].as_ref()?;
            let q = slot.shown?;
            Some(XrCompositionLayerQuad {
                ty: XrStructureType::COMPOSITION_LAYER_QUAD, next: ptr::null(), space,
                layer_flags: if q.alpha_blend { XrCompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA } else { XrCompositionLayerFlags(0) },
                eye_visibility: XrEyeVisibility::BOTH, sub_image: slot.chain.sub_image(0), pose: pose(q.pose),
                size: XrExtent2Df { width: q.size_m[0], height: q.size_m[1] },
            })
        })
    }

    pub(super) fn destroy(&mut self, xr: &LibOpenXr, dev: &Device) {
        WARP_SIZE.store(0, Ordering::Release);
        QUAD_LIMIT.store(0, Ordering::Release);
        for slot in self.quads.iter_mut().flatten() { slot.chain.destroy(xr, dev); }
        if let Some(depth) = self.depth.as_mut() { depth.chain.destroy(xr, dev); }
        if let Some(warp) = self.warp.as_mut() {
            warp.motion.destroy(xr, dev);
            warp.depth.chain.destroy(xr, dev);
        }
    }
}
