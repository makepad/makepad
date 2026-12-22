//! SPIR-V modules, descriptor layouts and render-pass-compatible pipeline variants. Vertex
//! fetch and instance storage match native vulkan.rs, including packed geometry word lanes.

use super::device::{error, lock, Device, VideoSampler};
use super::resources::vk_format;
use crate::cmds::PipelineLayout;
use crate::spirv::SpirvPipeline;
use crate::types::*;
use makepad_vulkan::vk;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub(super) const ABSENT: u32 = u32::MAX;
/// A video texture slot's shape (`SpirvPipeline::textures`): a combined image sampler.
pub(super) const VIDEO_SHAPE: u32 = 6;

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(super) struct PassKey { pub colors: [u32; MAX_COLOR_ATTACHMENTS], pub depth: u32, /** `pass_load` per colour attachment */ pub color_load: [u8; MAX_COLOR_ATTACHMENTS], pub depth_load: u8, pub stencil_load: u8, /** 1, or 2: a multiview pass */ pub views: u8, /** a fragment density map attachment after the others */ pub fdm: bool,
    /** samples per pixel: 1, or an MSAA pass (`Pass::samples`) rendering into multisampled attachments resolved into the pass's own at its end */ pub samples: u8,
    /** the depth is stored at the pass's end (`exec::depth_kept`), else nothing reads it and it stays in tile memory */ pub depth_kept: bool,
    /** an MSAA pass's multisampled images are stored at its end (`exec::twins_kept`), else they live for the pass alone (transient: resolved, never stored) */ pub ms_kept: bool }

pub(super) struct RenderPass { pub dev: Arc<Device>, pub raw: vk::RenderPass, pub key: PassKey }

fn predicted_variant(colors: [u32; MAX_COLOR_ATTACHMENTS], blend: u32, depth_features: vk::FormatFeatureFlags) -> Option<(PassKey, u32)> {
    let raw = blend & pipeline_blend::RAW != 0;
    if raw && !matches!(colors[0], format::RGBA16F | format::RGBA32F | format::R32F) { return None; }
    let has_depth = depth_features.contains(vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT);
    if !has_depth && colors == [ABSENT; MAX_COLOR_ATTACHMENTS] { return None; }
    let key = PassKey { colors, depth: if has_depth { format::DEPTH32F } else { ABSENT },
        color_load: [pass_load::DONT_CARE; MAX_COLOR_ATTACHMENTS], depth_load: pass_load::DONT_CARE, stencil_load: pass_load::DONT_CARE,
        views: 1, fdm: false, samples: 1, depth_kept: has_depth, ms_kept: false };
    // data targets are drawn raw unless the shader explicitly requests Add
    let blends = !raw && (blend & pipeline_blend::ADD != 0 || matches!(colors[0], format::BGRA8 | format::RGBA8 | format::RGBA16F));
    let mut flags = if has_depth { Draw::DEPTH_WRITE } else { 0 };
    if blends { flags |= Draw::BLEND; }
    Some((key, flags))
}

fn load_op(load: u8) -> vk::AttachmentLoadOp {
    match load {
        pass_load::LOAD => vk::AttachmentLoadOp::LOAD,
        pass_load::CLEAR => vk::AttachmentLoadOp::CLEAR,
        _ => vk::AttachmentLoadOp::DONT_CARE,
    }
}

impl RenderPass {
    pub fn new(dev: Arc<Device>, key: PassKey) -> Result<Arc<Self>, String> {
        if key.samples > 1 { return Self::multisampled(dev, key); }
        let mut attachments = Vec::new();
        let mut colors = Vec::new();
        let count = key.colors.iter().rposition(|f| *f != ABSENT).map_or(0, |i| i + 1);
        let sload = load_op(key.stencil_load);
        for i in 0..count {
            if key.colors[i] == ABSENT {
                // VK_ATTACHMENT_UNUSED is the all-ones attachment index.
                colors.push(vk::AttachmentReference::default().attachment(u32::MAX));
                continue;
            }
            colors.push(vk::AttachmentReference::default().attachment(attachments.len() as u32).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL));
            attachments.push(vk::AttachmentDescription::default().format(vk_format(key.colors[i]).ok_or("unknown color format")?)
                .samples(vk::SampleCountFlags::TYPE_1).load_op(load_op(key.color_load[i])).store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE).stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL).final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL));
        }
        let depth = vk::AttachmentReference::default().attachment(attachments.len() as u32).layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
        if key.depth != ABSENT {
            let store = if key.depth_kept { vk::AttachmentStoreOp::STORE } else { vk::AttachmentStoreOp::DONT_CARE };
            attachments.push(vk::AttachmentDescription::default().format(vk_format(key.depth).ok_or("unknown depth format")?)
                .samples(vk::SampleCountFlags::TYPE_1).load_op(load_op(key.depth_load)).store_op(store)
                .stencil_load_op(sload).stencil_store_op(store)
                .initial_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL).final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL));
        }
        let mut subpass = vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&colors);
        if key.depth != ABSENT { subpass = subpass.depth_stencil_attachment(&depth); }
        let subpasses = [subpass];
        // the fragment density map (an XR runtime's foveation): read only, in its own layout
        let mut density = vk::RenderPassFragmentDensityMapCreateInfoEXT::default()
            .fragment_density_map_attachment(vk::AttachmentReference::default().attachment(attachments.len() as u32).layout(vk::ImageLayout::FRAGMENT_DENSITY_MAP_OPTIMAL_EXT));
        if key.fdm {
            attachments.push(vk::AttachmentDescription::default().format(vk::Format::R8G8_UNORM).samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::DONT_CARE).store_op(vk::AttachmentStoreOp::DONT_CARE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE).stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::FRAGMENT_DENSITY_MAP_OPTIMAL_EXT).final_layout(vk::ImageLayout::FRAGMENT_DENSITY_MAP_OPTIMAL_EXT));
        }
        let mut info = vk::RenderPassCreateInfo::default().attachments(&attachments).subpasses(&subpasses);
        if key.fdm { info = info.next_render_pass_fragment_density_map_create_info_ext(&mut density); }
        // a multiview pass renders every view's layer (view mask: the low `views` bits); the
        // views are correlated (the eyes see nearly the same scene)
        let mask = [(1u32 << key.views.max(1)) - 1];
        let mut multiview = vk::RenderPassMultiviewCreateInfo { subpass_count: 1, p_view_masks: mask.as_ptr(), correlation_mask_count: 1,
            p_correlation_masks: mask.as_ptr(), ..Default::default() };
        if key.views > 1 { info = info.next_render_pass_multiview_create_info(&mut multiview); }
        let raw = unsafe { dev.raw.create_render_pass(&info, None) }.map_err(error)?;
        Ok(Arc::new(Self { dev, raw, key }))
    }
}

impl RenderPass {
    /// An MSAA pass (`key.samples` > 1, `VK_KHR_create_renderpass2` + `VK_KHR_depth_stencil_resolve`):
    /// the attachments are the multisampled colours, their resolve targets (the pass's own
    /// colour textures), the multisampled depth and its resolve target (the pass's depth texture,
    /// sample 0 of each pixel). The multisampled images load as the pass says and are stored
    /// (a pass that loads continues them: the second eye of a side-by-side target, a profiler's
    /// split); the resolve targets are written over in the render area only.
    fn multisampled(dev: Arc<Device>, key: PassKey) -> Result<Arc<Self>, String> {
        if key.fdm { return Err("an MSAA pass with a fragment density map".into()); }
        let samples = vk::SampleCountFlags(key.samples as u32);
        let count = key.colors.iter().rposition(|f| *f != ABSENT).map_or(0, |i| i + 1);
        let used: Vec<usize> = (0..count).filter(|i| key.colors[*i] != ABSENT).collect();
        let mut attachments = Vec::new();
        let colour = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
        // the multisampled images: stored for a pass that continues them, else resolved alone
        let ms_store = if key.ms_kept { vk::AttachmentStoreOp::STORE } else { vk::AttachmentStoreOp::DONT_CARE };
        for i in &used {
            let fmt = vk_format(key.colors[*i]).ok_or("unknown color format")?;
            attachments.push(vk::AttachmentDescription2::default().format(fmt).samples(samples).load_op(load_op(key.color_load[*i])).store_op(ms_store)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE).stencil_store_op(vk::AttachmentStoreOp::DONT_CARE).initial_layout(colour).final_layout(colour));
        }
        for i in &used {
            let fmt = vk_format(key.colors[*i]).ok_or("unknown color format")?;
            attachments.push(vk::AttachmentDescription2::default().format(fmt).samples(vk::SampleCountFlags::TYPE_1).load_op(vk::AttachmentLoadOp::DONT_CARE)
                .store_op(vk::AttachmentStoreOp::STORE).stencil_load_op(vk::AttachmentLoadOp::DONT_CARE).stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(colour).final_layout(colour));
        }
        // the colour references in slot order (an unused slot: VK_ATTACHMENT_UNUSED), and their resolves
        let unused = vk::AttachmentReference2::default().attachment(u32::MAX).aspect_mask(vk::ImageAspectFlags::COLOR);
        let mut colors = Vec::new();
        let mut resolves = Vec::new();
        for i in 0..count {
            match used.iter().position(|u| *u == i) {
                Some(k) => {
                    colors.push(vk::AttachmentReference2::default().attachment(k as u32).layout(colour).aspect_mask(vk::ImageAspectFlags::COLOR));
                    resolves.push(vk::AttachmentReference2::default().attachment((used.len() + k) as u32).layout(colour).aspect_mask(vk::ImageAspectFlags::COLOR));
                }
                None => { colors.push(unused); resolves.push(unused); }
            }
        }
        let depth_layout = vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL;
        let depth_at = attachments.len() as u32;
        let depth_aspect = if crate::types::format::has_stencil(key.depth) { vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL } else { vk::ImageAspectFlags::DEPTH };
        let sload = load_op(key.stencil_load);
        if key.depth != ABSENT {
            let fmt = vk_format(key.depth).ok_or("unknown depth format")?;
            attachments.push(vk::AttachmentDescription2::default().format(fmt).samples(samples).load_op(load_op(key.depth_load)).store_op(ms_store)
                .stencil_load_op(sload).stencil_store_op(ms_store).initial_layout(depth_layout).final_layout(depth_layout));
            attachments.push(vk::AttachmentDescription2::default().format(fmt).samples(vk::SampleCountFlags::TYPE_1).load_op(vk::AttachmentLoadOp::DONT_CARE)
                .store_op(vk::AttachmentStoreOp::STORE).stencil_load_op(vk::AttachmentLoadOp::DONT_CARE).stencil_store_op(vk::AttachmentStoreOp::STORE)
                .initial_layout(depth_layout).final_layout(depth_layout));
        }
        let depth = vk::AttachmentReference2::default().attachment(depth_at).layout(depth_layout).aspect_mask(depth_aspect);
        let depth_resolve = vk::AttachmentReference2::default().attachment(depth_at + 1).layout(depth_layout).aspect_mask(depth_aspect);
        // depth: sample 0 of each pixel (every device's mode)
        let mut resolve = vk::SubpassDescriptionDepthStencilResolve::default().depth_resolve_mode(vk::ResolveModeFlags::SAMPLE_ZERO)
            .stencil_resolve_mode(if depth_aspect.contains(vk::ImageAspectFlags::STENCIL) { vk::ResolveModeFlags::SAMPLE_ZERO } else { vk::ResolveModeFlags::empty() })
            .depth_stencil_resolve_attachment(&depth_resolve);
        let mask = (1u32 << key.views.max(1)) - 1;
        let mut subpass = vk::SubpassDescription2::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&colors).resolve_attachments(&resolves)
            .view_mask(if key.views > 1 { mask } else { 0 });
        if key.depth != ABSENT { subpass = subpass.depth_stencil_attachment(&depth).next_subpass_description_depth_stencil_resolve(&mut resolve); }
        let subpasses = [subpass];
        let masks = [mask];
        let mut info = vk::RenderPassCreateInfo2::default().attachments(&attachments).subpasses(&subpasses);
        if key.views > 1 { info = info.correlated_view_masks(&masks); }
        let raw = unsafe { dev.raw.create_render_pass2(&info, None) }.map_err(error)?;
        Ok(Arc::new(Self { dev, raw, key }))
    }
}

impl Drop for RenderPass { fn drop(&mut self) { unsafe { self.dev.raw.destroy_render_pass(self.raw, None); } } }

pub(super) struct Program {
    pub dev: Arc<Device>,
    pub desc: PipelineDesc,
    pub render_state: Option<RenderStateDesc>,
    pub name: String,
    pub code: SpirvPipeline,
    pub bindings: Vec<u32>,
    pub storage: Vec<StorageBinding>,
    pub vertex_stride: u32,
    pub layout: vk::PipelineLayout,
    pub descriptors: vk::DescriptorSetLayout,
    /// What a kept descriptor set names its layout and samplers by (`sets::serial`).
    pub serial: u64,
    pub descriptor_types: Vec<(u32, vk::DescriptorType)>,
    /// The bindings fed from the batch's upload arena (the uniform blocks, the pick block and
    /// the instance storage), by binding number: dynamic, so one written set serves every draw
    /// with the same buffers and textures and a draw binds it with its own offsets.
    pub dynamic: Vec<u32>,
    pub samplers: Vec<vk::Sampler>,
    /// The immutable samplers of its video texture slots (shape 6), in slot order: the layout
    /// was made with them (`State::select_video` picks the program whose samplers are the
    /// bound images').
    pub video: Vec<VideoSampler>,
    vertex: vk::ShaderModule,
    fragment: vk::ShaderModule,
    /// the multiview stages (null without them)
    xr_vertex: vk::ShaderModule,
    xr_fragment: vk::ShaderModule,
}

impl Program {
    /// `video`: the samplers of its video slots (`None`: an ordinary image's for each).
    #[allow(clippy::too_many_arguments)]
    pub fn new(dev: Arc<Device>, desc: PipelineDesc, render_state: Option<RenderStateDesc>, code: SpirvPipeline, bindings: Vec<u32>, vertex_stride: u32, storage: Vec<StorageBinding>, video: Option<&[VideoSampler]>, name: &str) -> Result<Arc<Self>, String> {
        if bindings.len() < pipeline_binding::BUFFERS || bindings.len() > pipeline_binding::BUFFERS + pipeline_binding::MAX_CUSTOM_BUFFERS
            || bindings[pipeline_binding::TEXTURES] as usize != code.textures.len() || vertex_stride % 4 != 0 {
            return Err("SPIR-V pipeline binding/layout mismatch".into());
        }
        if desc.blend & (pipeline_blend::ADD | pipeline_blend::RAW) == pipeline_blend::ADD {
            for (i, f) in desc.all_color_formats(render_state.as_ref()).into_iter().enumerate() {
                if desc.outputs & (1 << i) != 0 { require_add_blend(&dev, f, name)?; }
            }
        }
        let slots = code.textures.iter().filter(|t| **t == VIDEO_SHAPE).count();
        let video = match video {
            Some(v) if v.len() == slots => v.to_vec(),
            Some(_) => return Err("video samplers for a different number of video slots".into()),
            None if slots == 0 => Vec::new(),
            None => vec![dev.video_sampler(0, None)?; slots],
        };
        let mut out = Self { dev, desc, render_state, name: name.to_owned(), code, bindings, storage, vertex_stride, layout: vk::PipelineLayout::null(),
            descriptors: vk::DescriptorSetLayout::null(), serial: super::sets::serial(), descriptor_types: Vec::new(), dynamic: Vec::new(), samplers: Vec::new(), video,
            vertex: vk::ShaderModule::null(), fragment: vk::ShaderModule::null(),
            xr_vertex: vk::ShaderModule::null(), xr_fragment: vk::ShaderModule::null() };
        for (i, slot) in out.bindings.iter().enumerate() {
            if i != pipeline_binding::TEXTURES && *slot != pipeline_binding::NONE {
                // the fixed blocks come from the arena; custom uniform buffers are bound whole
                let ty = if i < pipeline_binding::BUFFERS { vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC } else { vk::DescriptorType::UNIFORM_BUFFER };
                out.descriptor_types.push((*slot, ty));
            }
        }
        for i in 0..out.code.textures.len() as u32 {
            // a video slot is a combined image sampler (its sampler immutable in the layout)
            let ty = match out.code.textures[i as usize] {
                VIDEO_SHAPE => vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                crate::TEXTURE_SHAPE_STORAGE => vk::DescriptorType::STORAGE_IMAGE,
                _ => vk::DescriptorType::SAMPLED_IMAGE,
            };
            out.descriptor_types.push((out.code.texture_base.checked_add(i).ok_or("texture binding overflow")?, ty));
            if out.code.pick_texture_base != ABSENT {
                out.descriptor_types.push((out.code.pick_texture_base.checked_add(i).ok_or("pick binding overflow")?, vk::DescriptorType::SAMPLED_IMAGE));
            }
        }
        for i in 0..out.code.samplers.len() as u32 {
            out.descriptor_types.push((out.code.sampler_base.checked_add(i).ok_or("sampler binding overflow")?, vk::DescriptorType::SAMPLER));
        }
        if out.code.depth_binding != ABSENT { out.descriptor_types.push((out.code.depth_binding, vk::DescriptorType::SAMPLED_IMAGE)); }
        if out.code.instance_binding != ABSENT { out.descriptor_types.push((out.code.instance_binding, vk::DescriptorType::STORAGE_BUFFER_DYNAMIC)); }
        if out.code.pick_binding != ABSENT { out.descriptor_types.push((out.code.pick_binding, vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)); }
        out.descriptor_types.sort_by_key(|b| b.0);
        out.dynamic = out.descriptor_types.iter().filter(|(_, ty)| matches!(*ty, vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC | vk::DescriptorType::STORAGE_BUFFER_DYNAMIC))
            .map(|(slot, _)| *slot).collect();
        if out.descriptor_types.windows(2).any(|p| p[0].0 == p[1].0) { return Err("overlapping Vulkan descriptor bindings".into()); }
        // every binding is visible to both stages: the per-stage limits apply to the whole set (a
        // driver that is not told refuses the pipeline with an unexplained error: PowerVR, ERROR_UNKNOWN)
        let limits = &out.dev.properties.limits;
        let count = |t: &[vk::DescriptorType]| out.descriptor_types.iter().filter(|(_, ty)| t.contains(ty)).count() as u32;
        let (uniform, storage) = ([vk::DescriptorType::UNIFORM_BUFFER, vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC], [vk::DescriptorType::STORAGE_BUFFER, vk::DescriptorType::STORAGE_BUFFER_DYNAMIC]);
        if count(&[vk::DescriptorType::STORAGE_IMAGE]) > 0 && out.dev.features.fragment_stores_and_atomics == 0 { return Err("fragment storage writes unsupported".into()); }
        for (t, max, what) in [(&[vk::DescriptorType::SAMPLED_IMAGE][..], limits.max_per_stage_descriptor_sampled_images, "sampled images"),
            (&[vk::DescriptorType::STORAGE_IMAGE][..], limits.max_per_stage_descriptor_storage_images, "storage images"),
            (&[vk::DescriptorType::SAMPLER][..], limits.max_per_stage_descriptor_samplers, "samplers"),
            (&uniform[..], limits.max_per_stage_descriptor_uniform_buffers, "uniform buffers"),
            (&storage[..], limits.max_per_stage_descriptor_storage_buffers, "storage buffers"),
            (&uniform[1..], limits.max_descriptor_set_uniform_buffers_dynamic, "dynamic uniform buffers"),
            (&storage[1..], limits.max_descriptor_set_storage_buffers_dynamic, "dynamic storage buffers")] {
            let n = count(t);
            if n > max { return Err(format!("the shader binds {n} {what} per stage, the device allows {max}")); }
        }
        let total = out.descriptor_types.len() as u32;
        if total > limits.max_per_stage_resources { return Err(format!("the shader binds {total} resources per stage, the device allows {}", limits.max_per_stage_resources)); }
        // the video slots' samplers, one array each (the layout binding points at it)
        let video_slots: Vec<u32> = (0..out.code.textures.len() as u32).filter(|i| out.code.textures[*i as usize] == VIDEO_SHAPE).map(|i| out.code.texture_base + i).collect();
        let immutable: Vec<[vk::Sampler; 1]> = out.video.iter().map(|v| [v.sampler]).collect();
        let bindings: Vec<_> = out.descriptor_types.iter().map(|(slot, ty)| {
            let b = vk::DescriptorSetLayoutBinding::default().binding(*slot).descriptor_type(*ty).descriptor_count(1).stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT);
            match video_slots.iter().position(|v| v == slot) {
                Some(k) if *ty == vk::DescriptorType::COMBINED_IMAGE_SAMPLER => b.immutable_samplers(&immutable[k]),
                _ => b,
            }
        }).collect();
        unsafe {
            out.descriptors = out.dev.raw.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None).map_err(error)?;
            let layouts = [out.descriptors];
            let push_size = out.desc.storage_push_size;
            if out.storage.iter().any(|b| b.offset % 8 != 0 || b.offset.checked_add(8).is_none_or(|n| n > push_size)) { return Err("invalid draw storage push layout".into()); }
            if push_size > 128 || (!out.storage.is_empty() && !out.dev.compute) { return Err("draw storage unsupported".into()); }
            if out.storage.iter().any(|b| b.writable != 0) && out.dev.features.fragment_stores_and_atomics == 0 { return Err("fragment storage writes unsupported".into()); }
            let push: Vec<_> = (push_size > 0).then(|| vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT).size(push_size)).into_iter().collect();
            out.layout = out.dev.raw.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts).push_constant_ranges(&push), None).map_err(error)?;
            out.vertex = out.dev.raw.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&out.code.vertex), None).map_err(error)?;
            out.fragment = out.dev.raw.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&out.code.fragment), None).map_err(error)?;
            if out.dev.multiview && !out.code.xr_vertex.is_empty() {
                out.xr_vertex = out.dev.raw.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&out.code.xr_vertex), None).map_err(error)?;
                out.xr_fragment = out.dev.raw.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&out.code.xr_fragment), None).map_err(error)?;
            }
            for s in &out.code.samplers {
                out.samplers.push(sampler(&out.dev, s, false)?);
            }
        }
        Ok(Arc::new(out))
    }
}

/// Whether sampler `s` blends texels (a linear filter, or a linear blend between mip levels),
/// which Vulkan allows only on a format with `SAMPLED_IMAGE_FILTER_LINEAR` (a depth compare is
/// exempt).
pub(super) fn blends(s: &crate::spirv::SpirvSampler) -> bool { !s.compare && (s.filter != 0 || !s.pixel) }

/// The sampler a draw's or a kernel's sampler `s` describes; `unfiltered`: its twin that blends
/// nothing (nearest within and between mip levels, no anisotropy).
pub(super) fn sampler(dev: &Device, s: &crate::spirv::SpirvSampler, unfiltered: bool) -> Result<vk::Sampler, String> {
    let filter = if s.filter == 0 || unfiltered { vk::Filter::NEAREST } else { vk::Filter::LINEAR };
    let address = match s.address { 0 => vk::SamplerAddressMode::REPEAT, 1 => vk::SamplerAddressMode::CLAMP_TO_EDGE,
        2 => vk::SamplerAddressMode::CLAMP_TO_BORDER, _ => vk::SamplerAddressMode::MIRRORED_REPEAT };
    if s.pixel && (s.compare || !matches!(s.address, 1 | 2)) { return Err("invalid unnormalized sampler".into()); }
    let mut info = vk::SamplerCreateInfo::default().mag_filter(filter).min_filter(filter)
        .mipmap_mode(if s.pixel || unfiltered { vk::SamplerMipmapMode::NEAREST } else { vk::SamplerMipmapMode::LINEAR })
        .address_mode_u(address).address_mode_v(address).address_mode_w(address)
        .border_color(vk::BorderColor::FLOAT_TRANSPARENT_BLACK).unnormalized_coordinates(s.pixel)
        .compare_enable(s.compare).compare_op(vk::CompareOp::LESS_OR_EQUAL).min_lod(0.0)
        .max_lod(if s.pixel { 0.0 } else { vk::LOD_CLAMP_NONE });
    if s.anisotropy > 1 && !unfiltered && dev.features.sampler_anisotropy == vk::TRUE {
        info = info.anisotropy_enable(true).max_anisotropy((s.anisotropy as f32).min(dev.properties.limits.max_sampler_anisotropy));
    }
    unsafe { dev.raw.create_sampler(&info, None) }.map_err(error)
}

/// Whether draw sampler `s` (`DrawExt::samplers`) blends texels, as [`blends`] tells for a
/// program's sampler.
pub(super) fn draw_sampler_blends(s: &HalSamplerDesc) -> bool { s.filter_flags & 8 == 0 && s.filter_flags & 7 != 0 }

/// Draw sampler `s` as the program's sampler `code` reads it: a comparison exactly when the
/// shader compares (Vulkan leaves a comparison sampler read without a reference, or a plain
/// one read with one, undefined), with the draw's compare op, or less-or-equal when it names none.
pub(super) fn draw_sampler_for(mut s: HalSamplerDesc, code: &crate::spirv::SpirvSampler) -> HalSamplerDesc {
    match (code.compare, s.filter_flags & 8 != 0) {
        (true, false) => { s.filter_flags |= 8; s.compare = 3; }
        (false, true) => { s.filter_flags &= !8; s.compare = 0; }
        _ => {}
    }
    s
}

/// The sampler a draw's own sampler `s` describes; `unfiltered`: its twin that blends nothing.
pub(super) fn draw_sampler(dev: &Device, s: &HalSamplerDesc, unfiltered: bool) -> Result<vk::Sampler, String> {
    let filter = |bit: u8| if s.filter_flags & bit == 0 || unfiltered { vk::Filter::NEAREST } else { vk::Filter::LINEAR };
    let address = |a: u8| match a { 1 => vk::SamplerAddressMode::REPEAT, 2 => vk::SamplerAddressMode::MIRRORED_REPEAT, _ => vk::SamplerAddressMode::CLAMP_TO_EDGE };
    let min_lod = f32::from(s.lod_min_q4) / 16.0;
    let max_lod = if s.lod_max_q2 == 255 { vk::LOD_CLAMP_NONE } else { (f32::from(s.lod_max_q2) / 4.0).max(min_lod) };
    let compare = s.filter_flags & 8 != 0;
    let mut info = vk::SamplerCreateInfo::default().mag_filter(filter(1)).min_filter(filter(2))
        .mipmap_mode(if s.filter_flags & 4 == 0 || unfiltered { vk::SamplerMipmapMode::NEAREST } else { vk::SamplerMipmapMode::LINEAR })
        .address_mode_u(address(s.address_u)).address_mode_v(address(s.address_v)).address_mode_w(address(s.address_w))
        .compare_enable(compare).compare_op(if compare { vk_compare(s.compare) } else { vk::CompareOp::ALWAYS })
        .min_lod(min_lod).max_lod(max_lod);
    if s.max_anisotropy > 1 && !unfiltered && dev.features.sampler_anisotropy == vk::TRUE {
        info = info.anisotropy_enable(true).max_anisotropy(f32::from(s.max_anisotropy).min(dev.properties.limits.max_sampler_anisotropy));
    }
    unsafe { dev.raw.create_sampler(&info, None) }.map_err(error)
}

impl Drop for Program {
    fn drop(&mut self) { unsafe {
        for s in self.samplers.drain(..) { self.dev.raw.destroy_sampler(s, None); }
        self.dev.raw.destroy_shader_module(self.vertex, None);
        self.dev.raw.destroy_shader_module(self.fragment, None);
        if self.xr_vertex != vk::ShaderModule::null() { self.dev.raw.destroy_shader_module(self.xr_vertex, None); }
        if self.xr_fragment != vk::ShaderModule::null() { self.dev.raw.destroy_shader_module(self.xr_fragment, None); }
        self.dev.raw.destroy_pipeline_layout(self.layout, None);
        self.dev.raw.destroy_descriptor_set_layout(self.descriptors, None);
    } }
}

pub(super) struct Pipeline { pub program: Arc<Program>, pub raw: vk::Pipeline }
impl Drop for Pipeline { fn drop(&mut self) { unsafe { self.program.dev.raw.destroy_pipeline(self.raw, None); } } }

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
/// A pipeline's render pass compatibility (formats, views, samples per pixel: a pipeline made
/// for an MSAA pass rasterises at its sample count and must never draw in another) and its
/// draw state.
struct VariantKey { colors: [u32; MAX_COLOR_ATTACHMENTS], depth: u32, flags: u32, views: u8, samples: u8, stencil_ref: u8, blend_color: [u32; 4] }

impl VariantKey {
    fn new(program: &Program, pass: PassKey, flags: u32, stencil_ref: u8, blend_color: [f32; 4]) -> Self {
        let mut flags = flags & (Draw::BLEND | Draw::CULL_MASK | Draw::DEPTH_WRITE | Draw::WIREFRAME | Draw::DEPTH_GREATER);
        if pass.depth == ABSENT { flags &= !(Draw::DEPTH_WRITE | Draw::DEPTH_GREATER); } // no depth attachment: the bit changes nothing
        if program.desc.blend & pipeline_blend::RAW != 0 { flags &= !Draw::BLEND; } // a raw write never blends: neither does the bit
        let (stencil_ref, blend_color) = if program.render_state.is_some() {
            (stencil_ref, blend_color.map(f32::to_bits))
        } else { (0, [0; 4]) };
        Self { colors: pass.colors, depth: pass.depth, flags, views: pass.views, samples: pass.samples.max(1), stencil_ref, blend_color }
    }
}

/// A driver call failed for want of host or device memory (as formatted by `device::error`):
/// it may succeed once there is room, so it is not a final failure.
pub(super) fn out_of_memory(e: &str) -> bool { e.contains("OUT_OF_DEVICE_MEMORY") || e.contains("OUT_OF_HOST_MEMORY") }

/// The first pipeline the driver refused to build from our SPIR-V, which spirv-val passes: old
/// Adreno compilers answer VK_INCOMPLETE. Android draws with GLES once it's set.
static REFUSED: OnceLock<String> = OnceLock::new();

fn note_refusal(e: &str) {
    if e.starts_with("Vulkan: ") && !out_of_memory(e) && !e.ends_with("DEVICE_LOST") { let _ = REFUSED.set(e.to_owned()); }
}

#[cfg(target_os = "android")]
pub fn refused_pipeline() -> Option<&'static str> { REFUSED.get().map(String::as_str) }

/// A pipeline's create, as the app sent it: the program is made from it (again on a device that
/// replaced a lost one). `key` names identical creates, which share one program.
pub(super) struct Source {
    pub desc: PipelineDesc,
    pub render_state: Option<RenderStateDesc>,
    pub name: String,
    pub code: SpirvPipeline,
    pub bindings: Vec<u32>,
    pub storage: Vec<StorageBinding>,
    pub stride: u32,
    pub key: Vec<u8>,
}

/// A program and the pipelines made from it. The likeliest pipeline (`predict`) is built with
/// the program; any other (a target layout plus the blend, depth-write and cull state) when a
/// draw first needs it (`select`). Only what is drawn with gets compiled (a driver pipeline
/// compile is milliseconds and tens of thousands of allocations on NVIDIA).
pub(super) struct State {
    /// what the program is made from: compiled again on a replacement device
    pub src: Arc<Source>,
    pub program: OnceLock<Result<Arc<Program>, String>>,
    variants: Mutex<HashMap<VariantKey, Result<Arc<Pipeline>, String>>>,
    /// Programs for video slots bound to other samplers than an ordinary image's (a decoder's
    /// pictures), and their pipelines; made at the first draw that needs them.
    video: Mutex<HashMap<Vec<VideoSampler>, Result<Arc<Program>, String>>>,
    video_variants: Mutex<HashMap<(Vec<VideoSampler>, VariantKey), Result<Arc<Pipeline>, String>>>,
    /// First terminal diagnostic per physical target layout, shared by identical programs.
    pub layout_failures: Mutex<Vec<(PipelineLayout, String)>>,
    pub epoch: AtomicU64,
    /// An Add variant failed: do not retry another layout or silently draw raw.
    blend_failed: AtomicBool,
    /// the sessions whose pipelines wait for this program while it compiles (programs are shared
    /// by shader content, so every session that created a pipeline with it is told); `None` once
    /// the compile has answered
    waiters: Mutex<Option<Vec<u32>>>,
    /// the compile's place in the queue (`Compilers`): a draw program's, lowered once a frame waits for it
    pub rank: Arc<std::sync::atomic::AtomicU8>,
}

impl State {
    pub fn new(src: Arc<Source>) -> Arc<Self> {
        Arc::new(Self { src, program: OnceLock::new(), variants: Mutex::new(HashMap::new()), video: Mutex::new(HashMap::new()), video_variants: Mutex::new(HashMap::new()),
            layout_failures: Mutex::default(), epoch: AtomicU64::new(0), blend_failed: AtomicBool::new(false), waiters: Mutex::new(Some(Vec::new())), rank: super::Compilers::rank(super::compile_rank::DRAW) })
    }

    /// Session `sid` has a pipeline on this program: its pump is woken when the compile answers.
    /// A program that has already answered needs no wake (the session's own turn sees it).
    pub fn wait(&self, sid: u32) {
        if let Some(waiters) = self.waiters.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            if !waiters.contains(&sid) { waiters.push(sid); }
        }
    }

    /// The compile answered: the sessions that waited for it.
    pub fn answered(&self) -> Vec<u32> {
        self.waiters.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default()
    }

    /// Builds, with the program and before it is announced ready, the pipeline its draws most
    /// often need: its own colour layout, writing depth where supported, blending into a
    /// colour format (scene, UI and shadow-value passes). That is the first pipeline of about
    /// two thirds of the programs an app draws with, and nearly every program draws with one
    /// pipeline only; those draws are complete in the first frame after PipelineReady. A
    /// raw-write program into a float format (simulation states, accumulators, value targets)
    /// is guessed the same way; other raw-write programs (pick ids, 8- and 16-bit data passes)
    /// are not: their layout is the pass's.
    pub fn predict(&self, program: &Arc<Program>) {
        let mut colors = [ABSENT; MAX_COLOR_ATTACHMENTS];
        for (i, f) in program.desc.all_color_formats(program.render_state.as_ref()).into_iter().enumerate() {
            if program.desc.outputs & (1 << i) != 0 { colors[i] = f; }
        }
        let depth_features = super::resources::format_features(&program.dev, format::DEPTH32F);
        let Some((key, flags)) = predicted_variant(colors, program.desc.blend, depth_features) else { return };
        let made = RenderPass::new(program.dev.clone(), key).and_then(|pass| create_variant(program.clone(), &pass, flags, 0, [0.0; 4]));
        if let Err(e) = &made { eprintln!("[hal-vulkan] pipeline variant: {e}"); note_refusal(e); }
        // out of memory is not this pipeline's failure: the first draw that needs it tries again
        if made.as_ref().is_err_and(|e| out_of_memory(e)) { return; }
        if let Err(log) = &made { self.reject_layout(key, log); }
        lock(&self.variants).insert(VariantKey::new(program, key, flags, 0, [0.0; 4]), made);
    }

    /// Whether a draw into a pass of `key` with `flags` would compile its pipeline now: the
    /// program is built and that variant is not.
    pub fn lacks(&self, key: PassKey, flags: u32) -> bool {
        if self.blend_failed.load(Ordering::Acquire) { return false; }
        let Some(Ok(program)) = self.program.get() else { return false };
        !lock(&self.variants).contains_key(&VariantKey::new(program, key, flags, 0, [0.0; 4]))
    }

    fn reject_layout(&self, key: PassKey, reason: &str) {
        // a layout names four colours: a wider pass's failure is told by its first four
        let layout = PipelineLayout { colors: std::array::from_fn(|i| key.colors[i]), depth: key.depth, views: key.views,
            samples: key.samples.max(1), window: Id::NONE };
        let mut failures = lock(&self.layout_failures);
        if failures.iter().any(|(l, _)| *l == layout) { return; }
        failures.push((layout, reason.to_owned()));
        if self.src.desc.blend & pipeline_blend::ADD != 0 {
            self.blend_failed.store(true, Ordering::Release);
        }
        self.epoch.fetch_add(1, Ordering::Release);
    }

    /// Preflight a draw on the compiler thread. A permanently unsupported
    /// target can already be refused when creating its compatible render pass.
    pub fn warm_variant(&self, dev: &Arc<Device>, key: PassKey, flags: u32) {
        match RenderPass::new(dev.clone(), key) {
            Ok(pass) => { self.select_ext(&pass, flags, 0, [0.0; 4]); }
            Err(reason) => {
                eprintln!("[hal-vulkan] render pass for a pipeline variant: {reason}");
                if out_of_memory(&reason) { return; }
                if let Some(Ok(program)) = self.program.get() {
                    let mut variants = lock(&self.variants);
                    if let Err(log) = variants.entry(VariantKey::new(program, key, flags, 0, [0.0; 4])).or_insert(Err(reason)) {
                        self.reject_layout(key, log);
                    }
                }
            }
        }
    }

    pub fn failure(&self) -> Option<String> {
        if let Some(Err(e)) = self.program.get() { return Some(e.clone()); }
        // Add promises blending in every target. Preserve its whole-program refusal.
        if self.blend_failed.load(Ordering::Acquire) {
            return lock(&self.layout_failures).first().map(|(_, log)| log.clone());
        }
        None
    }

    /// The pipeline for a draw into `pass` with `flags`. One the program was not built with is
    /// compiled here, before the frame is encoded: the frame waits for one driver compile
    /// rather than showing without the draw. None while the program itself compiles (the app
    /// paints again at PipelineReady) or when the pipeline failed.
    pub fn select(&self, pass: &RenderPass, flags: u32) -> Option<Arc<Pipeline>> {
        self.select_ext(pass, flags, 0, [0.0; 4])
    }

    pub fn select_ext(&self, pass: &RenderPass, flags: u32, stencil_ref: u8, blend_color: [f32; 4]) -> Option<Arc<Pipeline>> {
        if self.blend_failed.load(Ordering::Acquire) { return None; }
        let program = self.program.get()?.as_ref().ok()?.clone();
        let key = VariantKey::new(&program, pass.key, flags, stencil_ref, blend_color);
        if let Some(made) = lock(&self.variants).get(&key) { return made.as_ref().ok().cloned(); }
        let made = create_variant(program, pass, flags, stencil_ref, blend_color);
        if let Err(e) = &made { eprintln!("[hal-vulkan] pipeline variant: {e}"); note_refusal(e); }
        // out of memory is not kept: the next draw tries again (the frame skips it meanwhile)
        if made.as_ref().is_err_and(|e| out_of_memory(e)) { return None; }
        let mut variants = lock(&self.variants);
        let result = variants.entry(key).or_insert(made);
        if let Err(log) = result { self.reject_layout(pass.key, log); }
        result.as_ref().ok().cloned()
    }
}

impl State {
    /// [`State::select`] for a draw whose video slots are bound to images needing `video`
    /// samplers: the program made with those samplers (compiled here, at the first draw that
    /// needs it, as an unknown pass variant is) and its pipeline for `pass` and `flags`.
    pub fn select_video(&self, pass: &RenderPass, flags: u32, video: &[VideoSampler]) -> Option<Arc<Pipeline>> {
        if self.blend_failed.load(Ordering::Acquire) { return None; }
        let base = self.program.get()?.as_ref().ok()?.clone();
        if base.video == video { return self.select(pass, flags); }
        let program = {
            let mut programs = lock(&self.video);
            let made = programs.entry(video.to_vec()).or_insert_with(|| {
                let made = Program::new(base.dev.clone(), self.src.desc, self.src.render_state, self.src.code.clone(), self.src.bindings.clone(), self.src.stride, self.src.storage.clone(), Some(video), &self.src.name);
                if let Err(e) = &made { eprintln!("[hal-vulkan] video pipeline: {e}"); }
                made
            });
            match made {
                Ok(program) => program.clone(),
                Err(log) if out_of_memory(log) => { programs.remove(video); return None; }
                Err(log) => { self.reject_layout(pass.key, log); return None; }
            }
        };
        let key = (video.to_vec(), VariantKey::new(&program, pass.key, flags, 0, [0.0; 4]));
        if let Some(made) = lock(&self.video_variants).get(&key) { return made.as_ref().ok().cloned(); }
        let made = create_variant(program, pass, flags, 0, [0.0; 4]);
        if let Err(e) = &made { eprintln!("[hal-vulkan] video pipeline variant: {e}"); note_refusal(e); }
        if made.as_ref().is_err_and(|e| out_of_memory(e)) { return None; }
        let mut variants = lock(&self.video_variants);
        let result = variants.entry(key).or_insert(made);
        if let Err(log) = result { self.reject_layout(pass.key, log); }
        result.as_ref().ok().cloned()
    }
}

fn require_add_blend(dev: &Device, format: u32, name: &str) -> Result<(), String> {
    if !super::resources::format_features(dev, format).contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND) {
        return Err(format!("shader `{name}`: blend_op: @Add requires VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BLEND_BIT for target format {format}"));
    }
    Ok(())
}

fn vk_topology(t: u8) -> vk::PrimitiveTopology {
    match t {
        0 => vk::PrimitiveTopology::POINT_LIST,
        1 => vk::PrimitiveTopology::LINE_LIST,
        2 => vk::PrimitiveTopology::LINE_STRIP,
        4 => vk::PrimitiveTopology::TRIANGLE_STRIP,
        _ => vk::PrimitiveTopology::TRIANGLE_LIST,
    }
}

fn vk_compare(c: u8) -> vk::CompareOp {
    match c {
        0 => vk::CompareOp::NEVER,
        1 => vk::CompareOp::LESS,
        2 => vk::CompareOp::EQUAL,
        3 => vk::CompareOp::LESS_OR_EQUAL,
        4 => vk::CompareOp::GREATER,
        5 => vk::CompareOp::NOT_EQUAL,
        6 => vk::CompareOp::GREATER_OR_EQUAL,
        _ => vk::CompareOp::ALWAYS,
    }
}

fn vk_stencil_op(op: u8) -> vk::StencilOp {
    match op {
        0 => vk::StencilOp::KEEP,
        1 => vk::StencilOp::ZERO,
        2 => vk::StencilOp::REPLACE,
        3 => vk::StencilOp::INVERT,
        4 => vk::StencilOp::INCREMENT_AND_CLAMP,
        5 => vk::StencilOp::DECREMENT_AND_CLAMP,
        6 => vk::StencilOp::INCREMENT_AND_WRAP,
        7 => vk::StencilOp::DECREMENT_AND_WRAP,
        _ => vk::StencilOp::KEEP,
    }
}

fn vk_blend_factor(f: u8) -> vk::BlendFactor {
    match f {
        0 => vk::BlendFactor::ZERO,
        1 => vk::BlendFactor::ONE,
        2 => vk::BlendFactor::SRC_COLOR,
        3 => vk::BlendFactor::ONE_MINUS_SRC_COLOR,
        4 => vk::BlendFactor::SRC_ALPHA,
        5 => vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
        6 => vk::BlendFactor::DST_COLOR,
        7 => vk::BlendFactor::ONE_MINUS_DST_COLOR,
        8 => vk::BlendFactor::DST_ALPHA,
        9 => vk::BlendFactor::ONE_MINUS_DST_ALPHA,
        10 => vk::BlendFactor::SRC_ALPHA_SATURATE,
        11 => vk::BlendFactor::CONSTANT_COLOR,
        12 => vk::BlendFactor::ONE_MINUS_CONSTANT_COLOR,
        _ => vk::BlendFactor::ONE,
    }
}

fn vk_blend_op(op: u8) -> vk::BlendOp {
    match op {
        1 => vk::BlendOp::SUBTRACT,
        2 => vk::BlendOp::REVERSE_SUBTRACT,
        3 => vk::BlendOp::MIN,
        4 => vk::BlendOp::MAX,
        _ => vk::BlendOp::ADD,
    }
}

fn create_variant(program: Arc<Program>, pass: &RenderPass, flags: u32, stencil_ref: u8, blend_color: [f32; 4]) -> Result<Arc<Pipeline>, String> {
    let rs = program.render_state;
    let cull = if let Some(rs) = rs {
        match rs.cull {
            1 => vk::CullModeFlags::FRONT,
            2 => vk::CullModeFlags::BACK,
            _ => vk::CullModeFlags::NONE,
        }
    } else {
        match Draw::cull_mode(flags) {
            Some(CullMode::None) => vk::CullModeFlags::NONE,
            Some(CullMode::Back) => vk::CullModeFlags::BACK,
            Some(CullMode::Front) => vk::CullModeFlags::FRONT,
            None => return Err("conflicting Draw::CULL and Draw::CULL_FRONT flags".into()),
        }
    };
    let dev = &program.dev;
    let add = program.desc.blend & pipeline_blend::ADD != 0;
    if rs.is_none() && add && program.desc.blend & pipeline_blend::RAW == 0 && flags & Draw::BLEND != 0 {
        for (i, f) in pass.key.colors.iter().enumerate() {
            if *f != ABSENT && program.desc.outputs & (1 << i) != 0 { require_add_blend(dev, *f, &program.name)?; }
        }
    }
    // a multiview pass runs the multiview stages (each view's matrices by view index)
    let (vertex_module, fragment_module) = if pass.key.views > 1 {
        if program.xr_vertex == vk::ShaderModule::null() { return Err("the shader has no multiview stages for a multiview pass".into()); }
        (program.xr_vertex, program.xr_fragment)
    } else { (program.vertex, program.fragment) };
    let stages = [vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vertex_module).name(c"vertex_main"),
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fragment_module).name(c"fragment_main")];
    let words = program.vertex_stride / 4;
    let bindings = [vk::VertexInputBindingDescription::default().binding(0).stride(program.vertex_stride).input_rate(vk::VertexInputRate::VERTEX)];
    let attrs: Vec<_> = (0..words.div_ceil(4)).map(|i| vk::VertexInputAttributeDescription::default().location(i).binding(0).offset(i * 16)
        .format(match (words - i * 4).min(4) { 1 => vk::Format::R32_SFLOAT, 2 => vk::Format::R32G32_SFLOAT,
            3 => vk::Format::R32G32B32_SFLOAT, _ => vk::Format::R32G32B32A32_SFLOAT })).collect();
    let vertex = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(if words == 0 { &[] } else { &bindings }).vertex_attribute_descriptions(&attrs);
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(rs.map_or(vk::PrimitiveTopology::TRIANGLE_LIST, |r| vk_topology(r.topology)));
    let viewport = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
    let lines = flags & Draw::WIREFRAME != 0 && program.dev.features.fill_mode_non_solid == vk::TRUE;
    let mut raster = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(if lines { vk::PolygonMode::LINE } else { vk::PolygonMode::FILL })
        .cull_mode(cull)
        .front_face(if rs.is_some_and(|r| r.front_face == 1) { vk::FrontFace::CLOCKWISE } else { vk::FrontFace::COUNTER_CLOCKWISE })
        .line_width(1.0);
    if let Some(r) = rs {
        let slope = f32::from_bits(r.depth_bias_slope_bits);
        let clamp = f32::from_bits(r.depth_bias_clamp_bits);
        if r.depth_bias != 0 || slope != 0.0 {
            raster = raster.depth_bias_enable(true)
                .depth_bias_constant_factor(r.depth_bias as f32)
                .depth_bias_slope_factor(slope)
                .depth_bias_clamp(clamp);
        }
        raster = raster.depth_clamp_enable(r.state_flags & render_state_flags::UNCLIPPED_DEPTH != 0 && dev.features.depth_clamp == vk::TRUE);
    }
    let msaa = pass.key.samples > 1;
    let a2c = if let Some(r) = rs {
        r.state_flags & render_state_flags::ALPHA_TO_COVERAGE != 0
    } else {
        msaa && flags & Draw::BLEND == 0 && program.desc.blend & pipeline_blend::RAW == 0
    };
    let sample_mask = rs.map_or(u32::MAX, |r| r.sample_mask);
    let mut samples = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags(pass.key.samples.max(1) as u32))
        .alpha_to_coverage_enable(a2c).alpha_to_one_enable(rs.is_none() && a2c && dev.features.alpha_to_one == vk::TRUE);
    samples.p_sample_mask = &sample_mask;
    let count = pass.key.colors.iter().rposition(|f| *f != ABSENT).map_or(0, |i| i + 1);
    let attachments: Vec<_> = (0..count).map(|i| {
        if let Some(r) = rs {
            let mask = r.color_write_mask[i];
            let mut cm = vk::ColorComponentFlags::empty();
            if mask & 1 != 0 { cm |= vk::ColorComponentFlags::R; }
            if mask & 2 != 0 { cm |= vk::ColorComponentFlags::G; }
            if mask & 4 != 0 { cm |= vk::ColorComponentFlags::B; }
            if mask & 8 != 0 { cm |= vk::ColorComponentFlags::A; }
            let blend_on = r.blend_enable[i] != 0 && pass.key.colors[i] != ABSENT && !format::is_integer(pass.key.colors[i]);
            let [sc, dc, oc, sa, da, oa] = r.blend_params[i];
            vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(blend_on)
                .src_color_blend_factor(vk_blend_factor(sc))
                .dst_color_blend_factor(vk_blend_factor(dc))
                .color_blend_op(vk_blend_op(oc))
                .src_alpha_blend_factor(vk_blend_factor(sa))
                .dst_alpha_blend_factor(vk_blend_factor(da))
                .alpha_blend_op(vk_blend_op(oa))
                .color_write_mask(if pass.key.colors[i] != ABSENT { cm } else { vk::ColorComponentFlags::empty() })
        } else {
            let writes = program.desc.outputs & (1 << i) != 0 && pass.key.colors[i] != ABSENT;
            let blend = writes && flags & Draw::BLEND != 0 && program.desc.blend & pipeline_blend::RAW == 0 && !format::is_integer(pass.key.colors[i]);
            let op = if program.desc.blend & pipeline_blend::MAX != 0 { vk::BlendOp::MAX } else { vk::BlendOp::ADD };
            let dest = if add { vk::BlendFactor::ONE } else { vk::BlendFactor::ONE_MINUS_SRC_ALPHA };
            vk::PipelineColorBlendAttachmentState::default().blend_enable(blend)
                .src_color_blend_factor(vk::BlendFactor::ONE).dst_color_blend_factor(dest).color_blend_op(op)
                .src_alpha_blend_factor(vk::BlendFactor::ONE).dst_alpha_blend_factor(dest).alpha_blend_op(op)
                .color_write_mask(if writes { vk::ColorComponentFlags::R | vk::ColorComponentFlags::G | vk::ColorComponentFlags::B | vk::ColorComponentFlags::A } else { vk::ColorComponentFlags::empty() })
        }
    }).collect();
    if dev.features.independent_blend == vk::FALSE && attachments.windows(2).any(|a| a[0].blend_enable != a[1].blend_enable || a[0].color_write_mask != a[1].color_write_mask) {
        return Err("device lacks independent blend for this MRT layout".into());
    }
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments).blend_constants(blend_color);
    let depth = if let Some(r) = rs {
        let has_depth = pass.key.depth != ABSENT;
        let face = |s: [u8; 4]| vk::StencilOpState {
            fail_op: vk_stencil_op(s[1]),
            pass_op: vk_stencil_op(s[3]),
            depth_fail_op: vk_stencil_op(s[2]),
            compare_op: vk_compare(s[0]),
            compare_mask: r.stencil_read_mask as u32,
            write_mask: r.stencil_write_mask as u32,
            reference: stencil_ref as u32,
        };
        vk::PipelineDepthStencilStateCreateInfo::default()
            .depth_test_enable(has_depth && r.state_flags & render_state_flags::DEPTH_TEST != 0)
            .depth_write_enable(has_depth && r.state_flags & render_state_flags::DEPTH_WRITE != 0)
            .depth_compare_op(vk_compare(r.depth_compare))
            .stencil_test_enable(has_depth && r.state_flags & render_state_flags::STENCIL_TEST != 0)
            .front(face(r.stencil_front))
            .back(face(r.stencil_back))
    } else {
        vk::PipelineDepthStencilStateCreateInfo::default().depth_test_enable(pass.key.depth != ABSENT)
            .depth_write_enable(pass.key.depth != ABSENT && flags & Draw::DEPTH_WRITE != 0).depth_compare_op(if flags & Draw::DEPTH_GREATER != 0 { vk::CompareOp::GREATER } else { vk::CompareOp::LESS_OR_EQUAL })
    };
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
    let info = vk::GraphicsPipelineCreateInfo::default().stages(&stages).vertex_input_state(&vertex).input_assembly_state(&assembly)
        .viewport_state(&viewport).rasterization_state(&raster).multisample_state(&samples).depth_stencil_state(&depth)
        .color_blend_state(&blend).dynamic_state(&dynamic).layout(program.layout).render_pass(pass.raw).subpass(0);
    let raw = match unsafe { dev.raw.create_graphics_pipelines(dev.pipeline_cache, &[info], None) } {
        Ok(p) => {
            dev.pipelines_made.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            dev.pipeline_made_ns.store(crate::clock_ns(), std::sync::atomic::Ordering::Relaxed);
            p[0]
        }
        Err((partial, e)) => { for p in partial { unsafe { dev.raw.destroy_pipeline(p, None); } } return Err(error(e)); }
    };
    Ok(Arc::new(Pipeline { program, raw }))
}

#[cfg(test)]
mod tests {
    use super::{draw_sampler_for, predicted_variant, vk, ABSENT};
    use crate::spirv::SpirvSampler;
    use crate::types::{format, Draw, HalSamplerDesc, MAX_COLOR_ATTACHMENTS};

    #[test]
    fn predicted_depth_requires_attachment_support() {
        let mut colors = [ABSENT; MAX_COLOR_ATTACHMENTS];
        let transfer = vk::FormatFeatureFlags::TRANSFER_SRC;
        assert!(predicted_variant(colors, 0, transfer).is_none());
        colors[0] = format::RGBA8;
        let (pass, flags) = predicted_variant(colors, 0, transfer).unwrap();
        assert_eq!((pass.colors, pass.depth, pass.depth_kept, flags), (colors, ABSENT, false, Draw::BLEND));
        let (pass, flags) = predicted_variant(colors, 0, transfer | vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT).unwrap();
        assert_eq!((pass.colors, pass.depth, pass.depth_kept, flags), (colors, format::DEPTH32F, true, Draw::BLEND | Draw::DEPTH_WRITE));
    }

    /// A draw's sampler compares exactly when the shader's does: a web page's compare mode on a
    /// plain sampler is dropped, and a shadow sampler without one compares less-or-equal.
    #[test]
    fn draw_samplers_compare_as_the_shader_reads_them() {
        let shader = |compare| SpirvSampler { filter: 1, address: 1, compare, pixel: false, anisotropy: 1 };
        let comparing = HalSamplerDesc { filter_flags: 1 | 2 | 8, compare: 6, ..HalSamplerDesc::default() };
        let plain = HalSamplerDesc { filter_flags: 1 | 2, ..HalSamplerDesc::default() };
        let read = draw_sampler_for(comparing, &shader(false));
        assert_eq!((read.filter_flags, read.compare), (1 | 2, 0));
        let read = draw_sampler_for(plain, &shader(true));
        assert_eq!((read.filter_flags, read.compare), (1 | 2 | 8, 3));
        assert_eq!(draw_sampler_for(comparing, &shader(true)), comparing);
        assert_eq!(draw_sampler_for(plain, &shader(false)), plain);
    }
}
