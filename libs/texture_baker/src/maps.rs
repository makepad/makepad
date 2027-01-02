use makepad_draw::*;

/// How a baked map's bytes lie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapFormat { Rgba8, Bc7, Bc5, Astc4x4 }

impl MapFormat {
    /// Bytes of a square level.
    pub fn level_bytes(self, side: usize) -> usize {
        match self { Self::Rgba8 => side * side * 4, _ => side.div_ceil(4).pow(2) * 16 }
    }
}

/// One map with its whole mip chain, largest level first.
#[derive(Clone, Debug, PartialEq)]
pub struct BakedMap {
    pub format: MapFormat,
    pub size: usize,
    pub data: Vec<u8>,
}

impl BakedMap {
    /// The sides of the chain's levels, down to one texel.
    pub fn sides(size: usize) -> impl Iterator<Item = usize> { (0..=size.ilog2()).map(move |level| size >> level) }

    pub fn chain_bytes(format: MapFormat, size: usize) -> usize { Self::sides(size).map(|side| format.level_bytes(side)).sum() }

    pub fn level(&self, level: usize) -> &[u8] {
        let start: usize = Self::sides(self.size).take(level).map(|side| self.format.level_bytes(side)).sum();
        &self.data[start..start + self.format.level_bytes(self.size >> level)]
    }
}

/// The maps of one recipe, for a model's material or a painted layer.
#[derive(Clone, Debug, PartialEq)]
pub struct BakedSet {
    /// sRGB colour; alpha is a model's coverage, a layer's height.
    pub base_color: BakedMap,
    /// Tangent-space normals, +X = +U and +Y up the image. RGBA8 holds
    /// x, y, z and the height; blocks hold x and y, and z follows from them.
    /// A layer's alpha is its roughness.
    pub normal: BakedMap,
    /// Ambient occlusion, roughness and metalness in R, G and B. A layer has none.
    pub orm: Option<BakedMap>,
}

fn bgra(map: &BakedMap) -> impl Iterator<Item = u32> + '_ { map.data.chunks_exact(4).map(|c| u32::from_le_bytes([c[2], c[1], c[0], c[3]])) }

impl MapFormat {
    /// The blocks the platform knows it as; `None` for plain texels.
    fn blocks(self) -> Option<CompressedTextureFormat> {
        match self {
            Self::Rgba8 => None,
            Self::Bc7 => Some(CompressedTextureFormat::Bc7),
            Self::Bc5 => Some(CompressedTextureFormat::Bc5),
            Self::Astc4x4 => Some(CompressedTextureFormat::Astc4x4),
        }
    }
}

/// One map as a texture of its own, ready to upload with its mips.
pub fn texture_2d(map: &BakedMap, wrap: TextureWrap) -> TextureFormat {
    let (width, height, max_level, updated) = (map.size, map.size, Some(map.size.ilog2() as usize), TextureUpdated::Full);
    match map.format.blocks() {
        None => TextureFormat::VecMipBGRAu8_32 { width, height, data: Some(bgra(map).collect::<Vec<u32>>().into()), max_level, wrap, updated },
        Some(format) => TextureFormat::VecMipCompressed { width, height, format, data: Some(map.data.clone().into()), max_level, wrap, updated },
    }
}

/// Maps of one size and format as the layers of an array texture, ready to
/// upload with their mips.
pub fn texture_array(layers: &[&BakedMap], wrap: TextureWrap) -> Result<TextureFormat, String> {
    let Some(first) = layers.first() else { return Err("texture array: no layers".into()) };
    if layers.iter().any(|m| (m.format, m.size) != (first.format, first.size)) { return Err("texture array: the layers' sizes or formats differ".into()); }
    let (width, height, count, max_level, updated) = (first.size, first.size, layers.len(), Some(first.size.ilog2() as usize), TextureUpdated::Full);
    Ok(match first.format.blocks() {
        None => TextureFormat::VecArrayMipBGRAu8_32 { width, height, layers: count, data: Some(layers.iter().flat_map(|m| bgra(m)).collect::<Vec<u32>>().into()), max_level, wrap, updated },
        Some(format) => TextureFormat::VecArrayMipCompressed { width, height, layers: count, format, data: Some(layers.iter().flat_map(|m| &m.data).copied().collect::<Vec<u8>>().into()), max_level, wrap, updated },
    })
}
