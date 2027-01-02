//! Mutable GL images have independent sizes and formats. Keep compatible images together
//! in a hardware mip chain. A redefinition preserves the other mip levels and cube faces.

use makepad_web_types::{GpuDevice, GpuError, GpuTextureAspect, GpuTextureCopyEndpoint,
    GpuTextureCopyOp, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat, GpuTextureId, GpuTextureUsage};
use crate::constants as gl;
use crate::resources::GlTexture;
use crate::state::WebGlContext;

#[derive(Clone, Copy, Debug)]
pub(crate) struct TextureImage {
    pub id: GpuTextureId,
    pub mip: u32,
    pub layer: u32,
    pub width: u32,
    pub height: u32,
    pub format: GpuTextureFormat,
    pub internal: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct EmptyImage {
    pub size: [u32; 2],
    pub format: GpuTextureFormat,
    pub internal: u32,
}

impl TextureImage {
    fn sublevel(self, delta: u32, face: u32) -> Self {
        Self { mip: self.mip + delta, layer: face, width: (self.width >> delta).max(1),
            height: (self.height >> delta).max(1), ..self }
    }

    fn copy_to(self, device: &mut dyn GpuDevice, to: Self, layers: u32) -> Result<(), GpuError> {
        device.copy_texture(GpuTextureCopyOp { src: self.endpoint(), dst: to.endpoint(),
            extent: [self.width, self.height, layers], linear_filter: false })
    }

    fn endpoint(self) -> GpuTextureCopyEndpoint {
        GpuTextureCopyEndpoint::Texture { texture: self.id, mip_level: self.mip,
            origin: [0, 0, self.layer], aspect: GpuTextureAspect::All }
    }
}

impl WebGlContext {
    /// Redefines images of texture `id` as one step. While `edit` runs, no image of the texture is
    /// destroyed. If it fails, the texture is again what it was and only the images `edit` made go;
    /// otherwise the images it replaced go. A pending pass that uses the texture is submitted first:
    /// a refused pass gives its attachments' first clears back, and that is part of what the texture was.
    pub(crate) fn redefine_images<T, E>(&mut self, id: u64, edit: impl FnOnce(&mut Self) -> Result<T, E>) -> Result<T, E> {
        self.flush_if_pass_uses_images(id);
        let before = self.textures[&id].clone();
        let result = edit(self);
        let t = self.textures.get_mut(&id).unwrap();
        let dropped = if result.is_ok() { before } else { std::mem::replace(t, before) };
        let kept = t.image_ids();
        for image in dropped.image_ids() {
            if !kept.contains(&image) { self.device.destroy_texture(image); }
        }
        result
    }
}

/// The methods that redefine images destroy none: call them in [`WebGlContext::redefine_images`].
impl GlTexture {
    /// Update the primary allocation and its dimensions together.
    pub(crate) fn set_storage(
        &mut self, id: GpuTextureId, format: GpuTextureFormat, internal: u32, size: [u32; 3], levels: u32,
    ) {
        self.gpu_id = Some(id);
        self.format = format;
        self.gl_internal_format = internal;
        [self.width, self.height, self.depth_or_layers] = size;
        self.mip_levels = levels;
        self.defined = [0; 6];
    }

    pub(crate) fn image(&self, level: u32, layer: u32) -> Option<TextureImage> {
        let face = if self.target == Some(gl::TEXTURE_CUBE_MAP) { layer } else { 0 };
        if let Some(i) = self.separate_images.get(&(level, face)) { return Some(*i); }
        if !self.is_defined(level, face) { return None; }
        self.primary_image(level, layer)
    }

    fn primary_image(&self, level: u32, layer: u32) -> Option<TextureImage> {
        if level >= self.mip_levels { return None; }
        Some(TextureImage { id: self.gpu_id?, mip: level, layer, width: (self.width >> level).max(1),
            height: (self.height >> level).max(1), format: self.format, internal: self.gl_internal_format })
    }

    /// Every allocation that holds an image, once.
    fn image_ids(&self) -> Vec<GpuTextureId> {
        let mut ids: Vec<_> = self.separate_images.values().map(|i| i.id).chain(self.gpu_id).collect();
        ids.sort_unstable_by_key(|id| id.0);
        ids.dedup();
        ids
    }

    pub(crate) fn define_empty(&mut self, level: u32, face: u32, image: EmptyImage) {
        self.empty_images.insert((level, face), image);
        self.separate_images.remove(&(level, face));
        self.upload_types.remove(&(level, face));
        self.defined[face as usize] &= !(1 << level);
        self.uninit_ds.retain(|p| *p != (level, face));
    }

    pub(crate) fn release_images(&mut self, device: &mut dyn GpuDevice) {
        for id in self.image_ids() { device.destroy_texture(id); }
        self.forget_images();
    }

    /// Leaves the texture without images.
    pub(crate) fn forget_images(&mut self) {
        self.empty_images.clear();
        self.upload_types.clear();
        self.separate_images.clear();
        self.gpu_id = None;
    }

    /// The caller orders this allocation with prior draws and initializes the returned image.
    pub(crate) fn define_image(&mut self, device: &mut dyn GpuDevice, level: u32, face: u32,
        width: u32, height: u32, format: GpuTextureFormat, internal: u32, usage: GpuTextureUsage) -> Result<(TextureImage, bool), GpuError> {
        let key = (level, face);
        let same_shape = |i: &TextureImage| (i.width, i.height, i.format, i.internal) == (width, height, format, internal);
        if let Some(image) = self.primary_image(level, face).filter(same_shape) {
            self.empty_images.remove(&key);
            self.separate_images.remove(&key);
            self.define(level, face);
            return Ok((image, false));
        }
        if let Some(image) = self.separate_images.get(&key).filter(|i| same_shape(i)).copied() { return Ok((image, false)); }
        let parent = self.separate_images.iter().filter_map(|(&(l, _), i)| {
            let delta = level.checked_sub(l)?;
            if delta >= 32 - i.width.max(i.height).leading_zeros() { return None; }
            let next = i.sublevel(delta, face);
            same_shape(&next).then_some((l, next))
        }).min_by_key(|(l, _)| *l);
        if let Some((_, image)) = parent {
            self.empty_images.remove(&key);
            self.separate_images.insert(key, image);
            self.defined[face as usize] &= !(1 << level);
            return Ok((image, false));
        }
        let cube = self.target == Some(gl::TEXTURE_CUBE_MAP);
        let layers = if cube { 6 } else { 1 };
        let mips = 32 - width.max(height).leading_zeros();
        let id = device.create_texture(GpuTextureDesc {
            width, height, depth_or_array_layers: layers, mip_level_count: mips, sample_count: 1,
            dimension: GpuTextureDimension::D2, format, usage,
            is_cubemap: cube, is_array: false, label: None,
        })?;
        self.empty_images.remove(&key);
        let image = TextureImage { id, mip: 0, layer: face, width, height, format, internal };
        if level != 0 || (cube && face != 0 && self.gpu_id.is_some()) {
            self.separate_images.insert(key, image);
            self.defined[face as usize] &= !(1 << level);
            self.collect_mip_images(device, level, image)?;
            return Ok((image, true));
        }
        // The other images of the previous allocation stay until redefined or copied.
        for l in 0..self.mip_levels {
            for f in 0..layers {
                if (l, f) != key && self.is_defined(l, f) {
                    if let Some(i) = self.primary_image(l, f) { self.separate_images.entry((l, f)).or_insert(i); }
                }
            }
        }
        self.set_storage(id, format, internal, [width, height, layers], mips);
        self.separate_images.remove(&key);
        self.define(level, face);
        self.collect_mip_images(device, level, image)?;
        Ok((image, true))
    }

    fn collect_mip_images(&mut self, device: &mut dyn GpuDevice, base: u32, root: TextureImage) -> Result<(), GpuError> {
        let keys: Vec<_> = self.separate_images.keys().copied().collect();
        let levels = 32 - root.width.max(root.height).leading_zeros();
        for (level, face) in keys {
            let from = self.separate_images[&(level, face)];
            if from.id == root.id || level < base || level - base >= levels { continue; }
            let to = root.sublevel(level - base, face);
            if (from.width, from.height, from.format, from.internal) != (to.width, to.height, to.format, to.internal) { continue; }
            from.copy_to(device, to, 1)?;
            self.store_image(level, face, to);
        }
        Ok(())
    }

    fn store_image(&mut self, level: u32, face: u32, image: TextureImage) {
        self.empty_images.remove(&(level, face));
        if self.gpu_id == Some(image.id) {
            self.define(level, face);
            self.separate_images.remove(&(level, face));
        } else {
            self.defined[face as usize] &= !(1 << level);
            self.separate_images.insert((level, face), image);
        }
    }

    /// Fills the levels after `root`, the base level. Other levels keep their texels, and a refusal
    /// changes no level: unless the device fills the whole allocation in one step, a new one replaces it.
    pub(crate) fn generate_levels(&mut self, device: &mut dyn GpuDevice, mut root: TextureImage, usage: GpuTextureUsage) -> Result<(), GpuError> {
        let (base, last) = (self.base_image_level(), self.last_image_level());
        if last <= base { return Ok(()); }
        let volume = self.target == Some(gl::TEXTURE_3D);
        let cube = self.target == Some(gl::TEXTURE_CUBE_MAP);
        let array = self.target == Some(gl::TEXTURE_2D_ARRAY);
        let faces = if cube { 6 } else { 1 };
        let depth = if cube { 6 } else { self.depth_or_layers.max(1) };
        let slices = |level: u32| if volume { (depth >> level).max(1) } else { depth };
        let levels = last - base + 1;
        let primary = self.gpu_id == Some(root.id);
        let capacity = if primary { self.mip_levels } else { 32 - root.width.max(root.height).leading_zeros() };
        if root.mip == 0 && levels == capacity {
            device.generate_mipmaps(root.id)?;
        } else {
            let own: Vec<_> = (0..32).filter_map(|level| {
                let image = (0..faces).find_map(|f| self.image(level, f).filter(|i| i.id == root.id))?;
                Some((level, TextureImage { layer: 0, ..image }))
            }).collect();
            // A separate allocation starts at its first level still in use.
            let top = if primary { self.primary_image(0, 0) } else { own.first().map(|(_, i)| *i) }.unwrap_or(root);
            let mips = if primary { self.mip_levels } else { 32 - top.width.max(top.height).leading_zeros() };
            let desc = |size: TextureImage, depth_or_array_layers, mip_level_count| GpuTextureDesc {
                width: size.width, height: size.height, depth_or_array_layers, mip_level_count, sample_count: 1,
                dimension: if volume { GpuTextureDimension::D3 } else { GpuTextureDimension::D2 },
                format: root.format, usage, is_cubemap: cube, is_array: array, label: None,
            };
            // HAL generates a whole chain. Isolate the specified range to preserve levels outside it.
            let temp = device.create_texture(desc(root, slices(base), levels))?;
            let scratch = TextureImage { id: temp, mip: 0, layer: 0, ..root };
            let result = device.create_texture(desc(top, depth, mips)).and_then(|id| {
                let moved = |image: TextureImage| TextureImage { id, mip: image.mip - top.mip, ..image };
                let filled = (|| {
                    root.copy_to(device, scratch, slices(base))?;
                    device.generate_mipmaps(temp)?;
                    for &(level, image) in own.iter().filter(|(l, _)| *l <= base || *l > last) {
                        image.copy_to(device, moved(image), slices(level))?;
                    }
                    for delta in 1..levels {
                        scratch.sublevel(delta, 0).copy_to(device, moved(root).sublevel(delta, 0), slices(base + delta))?;
                    }
                    Ok(())
                })();
                if let Err(error) = filled {
                    device.destroy_texture(id);
                    return Err(error);
                }
                if primary { self.gpu_id = Some(id); }
                for image in self.separate_images.values_mut().filter(|i| i.id == root.id) { *image = moved(*image); }
                root = moved(root);
                Ok(())
            });
            device.destroy_texture(temp);
            result?;
        }
        for level in base+1..=last {
            for face in 0..faces {
                self.store_image(level, face, root.sublevel(level - base, face));
                if let Some(ty) = self.upload_types.get(&(base, face)).copied() { self.upload_types.insert((level, face), ty); }
                else { self.upload_types.remove(&(level, face)); }
            }
        }
        Ok(())
    }
}
