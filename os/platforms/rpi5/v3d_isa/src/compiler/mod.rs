//! Shader state and streams are independent of the host shader frontend.
//! The default feature adds the shared Makepad IR adapter.
use alloc::{vec, vec::Vec};

mod emit;
mod binary;
#[cfg(feature = "std")]
mod bindings;
pub use emit::{ShaderBuilder, Value};
#[cfg(feature = "std")]
mod lower;
#[cfg(feature = "std")]
mod math;
#[cfg(feature = "std")]
pub use lower::{compile_draw, compile_draw_with_format};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorFormat {
    #[default]
    Rgba8,
    Rgba16F,
}

/// One word, in consumption order. User offsets are tight 32-bit words
/// relative to the indicated ShaderOutput IO. Texture slots index textures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UniformSource {
    User { io: usize, word: u32 },
    /// Resolved HAL block and word, used by compile_dialect.
    Word { block: u8, word: u32 },
    ViewportScaleX,
    ViewportScaleY,
    ViewportScaleZ,
    ViewportOffsetZ,
    Constant(u32),
    Texture(u32),
    Sampler(u32),
    TextureSize { slot: u32, axis: u8 },
    TlbColor { target: u8, format: ColorFormat },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureBinding {
    pub io: usize,
    /// Index into ShaderOutput.samplers. Size-only queries have no sampler.
    pub sampler: Option<u32>,
    /// HAL texture slot and sampler settings, filled by the dialect compiler.
    pub state: Option<SamplerState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamplerState {
    pub binding: u32,
    pub linear: bool,
    pub address: AddressMode,
    pub anisotropy: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressMode {
    ClampToEdge,
    ClampToZero,
    Repeat,
    MirroredRepeat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attribute {
    pub instance: bool,
    /// Word offset relative to the start of a vertex or instance.
    pub offset: u16,
    pub words: u8,
    pub cs_words: u8,
    pub vs_words: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderBinary {
    pub code: Vec<u64>,
    pub uniforms: Vec<UniformSource>,
    pub vpm_input_words: u16,
    pub vpm_output_words: u16,
    pub threads: u8,
    pub single_seg: bool,
    pub reads_instance_id: bool,
}

pub type CoordinateShader = ShaderBinary;
pub type VertexShader = ShaderBinary;
pub type FragmentShader = ShaderBinary;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledV3dProgram {
    pub cs: CoordinateShader,
    pub vs: VertexShader,
    pub fs: FragmentShader,
    pub geometry_words: u16,
    pub instance_words: u16,
    pub attributes: Vec<Attribute>,
    pub textures: Vec<TextureBinding>,
    pub varying_count: u8,
    /// Bit i describes scalar varying i, in VPM output order.
    pub flat_shade_mask: u128,
    pub point_size: bool,
    pub uses_discard: bool,
    pub writes_z: bool,
}

/// The solid quad uses a constant RGBA attribute at each corner.
pub fn golden_solid_quad() -> CompiledV3dProgram {
    golden_interpolated_triangle()
}

pub fn golden_interpolated_triangle() -> CompiledV3dProgram {
    golden_draw(false)
}

pub fn golden_textured_quad() -> CompiledV3dProgram {
    golden_draw(true)
}

fn golden_draw(textured: bool) -> CompiledV3dProgram {
    use crate::golden::{CS, VS, COLOR_FS, TEXTURE_FS};
    use UniformSource::*;
    let vertex = |code, input, output| ShaderBinary {
        code,
        uniforms: vec![ViewportScaleX, ViewportScaleY, Constant(0)],
        vpm_input_words: input,
        vpm_output_words: output,
        threads: 4, single_seg: true, reads_instance_id: false,
    };
    let mut vs = VS.to_vec();
    let mut textures = Vec::new();
    let mut uniforms = Vec::new();
    let (fs, n) = if textured {
        // §5.2 supplies four varying lanes. Keep the first two for §5.4's UV.
        vs.drain(17..19);
        vs.drain(4..6);
        textures.push(TextureBinding { io: 0, sampler: Some(0), state: None });
        uniforms.push(Texture(0));
        (TEXTURE_FS.to_vec(), 2)
    } else {
        (COLOR_FS.to_vec(), 4)
    };
    uniforms.push(TlbColor { target: 0, format: ColorFormat::Rgba8 });
    let count = u16::from(n);
    CompiledV3dProgram {
        cs: vertex(CS.to_vec(), 2, 7),
        vs: vertex(vs, 2 + count, 3 + count),
        fs: ShaderBinary {
            code: fs, uniforms, vpm_input_words: 0, vpm_output_words: 0,
            threads: 4, single_seg: !textured, reads_instance_id: false,
        },
        geometry_words: 2 + count, instance_words: 0,
        attributes: vec![
            Attribute { instance: false, offset: 0, words: 2, cs_words: 2, vs_words: 2 },
            Attribute { instance: false, offset: 2, words: n, cs_words: 0, vs_words: n },
        ],
        textures, varying_count: n, flat_shade_mask: 0,
        point_size: false, uses_discard: false, writes_z: false,
    }
}
