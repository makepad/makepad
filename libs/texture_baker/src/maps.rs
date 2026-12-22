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

/// The maps of one recipe.
#[derive(Clone, Debug, PartialEq)]
pub struct BakedSet {
    /// sRGB colour, and coverage in alpha.
    pub base_color: BakedMap,
    /// Tangent-space normals, +X = +U and +Y up the image. RGBA8 holds
    /// x, y, z and the height; blocks hold x and y, and z follows from them.
    pub normal: BakedMap,
    /// Ambient occlusion, roughness and metalness in R, G and B.
    pub orm: BakedMap,
}

/// Maps of one size and format as the layers of an array texture, ready to
/// upload with their mips.
pub fn texture_array(layers: &[&BakedMap], wrap: TextureWrap) -> Result<TextureFormat, String> {
    let Some(first) = layers.first() else { return Err("texture array: no layers".into()) };
    if layers.iter().any(|m| (m.format, m.size) != (first.format, first.size)) { return Err("texture array: the layers' sizes or formats differ".into()); }
    let (width, height, count) = (first.size, first.size, layers.len());
    let max_level = Some(first.size.ilog2() as usize);
    let format = match first.format {
        MapFormat::Rgba8 => {
            let data = layers.iter().flat_map(|m| m.data.chunks_exact(4)).map(|c| u32::from_le_bytes([c[2], c[1], c[0], c[3]])).collect::<Vec<u32>>();
            return Ok(TextureFormat::VecArrayMipBGRAu8_32 { width, height, layers: count, data: Some(data.into()), max_level, wrap, updated: TextureUpdated::Full });
        }
        MapFormat::Bc7 => CompressedTextureFormat::Bc7,
        MapFormat::Bc5 => CompressedTextureFormat::Bc5,
        MapFormat::Astc4x4 => CompressedTextureFormat::Astc4x4,
    };
    let data = layers.iter().flat_map(|m| &m.data).copied().collect::<Vec<u8>>();
    Ok(TextureFormat::VecArrayMipCompressed { width, height, layers: count, format, data: Some(data.into()), max_level, wrap, updated: TextureUpdated::Full })
}
