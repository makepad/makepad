//! Texture completeness, effective mip levels and the incomplete-texture sampling value.

use std::collections::{HashMap, HashSet};
use makepad_web_types::{GpuDevice, GpuResourceBinding, GpuSamplerDesc, GpuShaderVarType as T,
    GpuTexDataLayout, GpuTextureAspect, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat,
    GpuTextureId, GpuTextureSampleType as Sample, GpuTextureUsage, GpuTextureViewDimension as Dim, GpuTextureWriteDst};

use crate::constants as gl;
use crate::resources::{GlTexture, Sampling};

impl GlTexture {
    pub(crate) fn base_image_level(&self) -> u32 {
        if self.immutable { self.base_level.min(self.mip_levels.saturating_sub(1)) } else { self.base_level }
    }

    pub(crate) fn last_image_level(&self) -> u32 {
        let base = self.base_image_level();
        let Some(image) = self.image(base, 0) else { return base };
        let depth = if self.target == Some(gl::TEXTURE_3D) { self.depth_or_layers.checked_shr(base).unwrap_or(0) } else { 1 };
        let q = base + (31 - image.width.max(image.height).max(depth).leading_zeros());
        if self.immutable { q.min(self.max_level.max(base)).min(self.mip_levels - 1) } else { q.min(self.max_level) }
    }

    pub(crate) fn level_complete(&self, level: u32) -> bool {
        let Some(image) = self.image(level, 0) else { return false };
        if self.target != Some(gl::TEXTURE_CUBE_MAP) { return true; }
        image.width == image.height && (1..6).all(|f| self.image(level, f).is_some_and(|other|
            (other.width, other.height, other.internal, other.format) == (image.width, image.height, image.internal, image.format)))
    }

    pub(crate) fn mip_complete(&self) -> bool {
        let (base, last) = (self.base_image_level(), self.last_image_level());
        let Some(image) = self.image(base, 0) else { return false };
        base <= last && (base..=last).all(|l| self.level_complete(l) && self.image(l, 0).is_some_and(|other|
            (other.width, other.height, other.internal, other.format) ==
            ((image.width >> (l-base)).max(1), (image.height >> (l-base)).max(1), image.internal, image.format)))
    }

    pub(crate) fn samples_stencil(&self, format: GpuTextureFormat) -> bool {
        self.stencil_mode && format.has_stencil()
    }

    pub(crate) fn sampled_levels(&self, webgl2: bool, exts: &HashSet<&'static str>, sampling: &Sampling) -> Option<(u32, u32)> {
        let (min, mag) = (sampling.min_filter, sampling.mag_filter);
        let [s, t, _] = sampling.wrap;
        let base = self.base_image_level();
        let mips = !matches!(min, gl::NEAREST | gl::LINEAR);
        if base > self.last_image_level() || !self.level_complete(base) || (mips && !self.mip_complete()) { return None; }
        let image = self.image(base, 0)?;
        if !webgl2 && !(image.width.is_power_of_two() && image.height.is_power_of_two())
            && (mips || s != gl::CLAMP_TO_EDGE || t != gl::CLAMP_TO_EDGE) { return None; }
        let linear = mag != gl::NEAREST || !matches!(min, gl::NEAREST | gl::NEAREST_MIPMAP_NEAREST);
        use GpuTextureFormat::*;
        if linear && match image.format {
            R16Float | Rg16Float | Rgba16Float => !webgl2 && !exts.contains("OES_texture_half_float_linear"),
            R32Float | Rg32Float | Rgba32Float => !exts.contains("OES_texture_float_linear"),
            R8Sint | Rg8Sint | Rgba8Sint | R16Sint | Rg16Sint | Rgba16Sint | R32Sint | Rg32Sint | Rgba32Sint
                | R8Uint | Rg8Uint | Rgba8Uint | R16Uint | Rg16Uint | Rgba16Uint | R32Uint | Rg32Uint | Rgba32Uint | Rgb10a2Uint => true,
            // Sized depth formats filter only through a comparison, and stencil never does.
            Depth16Unorm | Depth24Plus | Depth32Float | Depth24PlusStencil8 | Depth32FloatStencil8 =>
                webgl2 && (sampling.compare_mode == gl::NONE || self.samples_stencil(image.format)),
            _ => false,
        } { return None; }
        Some((base, if mips { self.last_image_level() } else { base }))
    }
}

/// Linking fixes each sampler slot's dimension and sample type. Only its unit
/// can change between draws.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SamplerSlot {
    pub unit: u32,
    pub dimension: Dim,
    pub sample_type: Sample,
}

impl SamplerSlot {
    pub(crate) fn new(ty: T) -> Self {
        let dimension = match ty {
            T::SamplerCube | T::ISamplerCube | T::USamplerCube | T::SamplerCubeShadow => Dim::Cube,
            T::Sampler3d | T::ISampler3d | T::USampler3d => Dim::D3,
            T::Sampler2dArray | T::ISampler2dArray | T::USampler2dArray | T::Sampler2dArrayShadow => Dim::D2Array,
            _ => Dim::D2,
        };
        let sample_type = match ty {
            T::ISampler2d | T::ISampler3d | T::ISamplerCube | T::ISampler2dArray => Sample::Sint,
            T::USampler2d | T::USampler3d | T::USamplerCube | T::USampler2dArray => Sample::Uint,
            T::Sampler2dShadow | T::SamplerCubeShadow | T::Sampler2dArrayShadow => Sample::Depth,
            _ => Sample::Float,
        };
        Self { unit: 0, dimension, sample_type }
    }
}

#[derive(Default)]
pub(crate) struct IncompleteTextures(HashMap<(Dim, GpuTextureFormat), GpuTextureId>);

impl IncompleteTextures {
    pub(crate) fn bind(&mut self, device: &mut dyn GpuDevice, slot: u32, sampler: SamplerSlot, out: &mut Vec<GpuResourceBinding>) -> Result<(), u32> {
        let dim = sampler.dimension;
        let layers = if dim == Dim::Cube { 6 } else { 1 };
        let fmt = match sampler.sample_type {
            Sample::Sint => GpuTextureFormat::Rgba8Sint,
            Sample::Uint => GpuTextureFormat::Rgba8Uint,
            Sample::Depth => GpuTextureFormat::Depth32Float,
            _ => GpuTextureFormat::Rgba8Unorm,
        };
        let texture = if let Some(&id) = self.0.get(&(dim,fmt)) { id } else {
            let id = device.create_texture(GpuTextureDesc {
                width: 1, height: 1, depth_or_array_layers: layers, mip_level_count: 1, sample_count: 1,
                dimension: if dim == Dim::D3 { GpuTextureDimension::D3 } else { GpuTextureDimension::D2 },
                is_cubemap: dim == Dim::Cube, is_array: dim == Dim::D2Array, format: fmt,
                usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST), label: None,
            }).map_err(|_| gl::OUT_OF_MEMORY)?;
            if !fmt.has_depth() {
                let px = [0, 0, 0, if fmt == GpuTextureFormat::Rgba8Unorm { 255 } else { 1 }];
                let faces = [px; 6];
                if device.write_texture(GpuTextureWriteDst {
                    texture: id, mip_level: 0, origin: [0;3], aspect: GpuTextureAspect::All,
                }, &faces.as_flattened()[..layers as usize * 4], GpuTexDataLayout {
                    offset: 0, bytes_per_row: Some(4), rows_per_image: Some(1), width: 1, height: 1,
                    depth_or_array_layers: layers, flip_y: false, premultiply_alpha: false,
                }).is_err() { device.destroy_texture(id); return Err(gl::OUT_OF_MEMORY); }
            }
            self.0.insert((dim,fmt), id);
            id
        };
        out.push(GpuResourceBinding::Texture { sampled_format: None, group: 0, binding: slot, texture, base_mip: 0, mip_count: 1, base_layer: 0, layer_count: layers, dimension: dim });
        let mut sampler = GpuSamplerDesc::default();
        if fmt.has_depth() { sampler.compare = Some(makepad_web_types::GpuCompareFunction::Never); }
        out.push(GpuResourceBinding::Sampler { group: 0, binding: slot, sampler });
        Ok(())
    }
}
