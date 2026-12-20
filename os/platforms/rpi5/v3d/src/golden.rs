//! Triangle smoke test, docs/hw-specs/rpi5-v3d-71-qpu-isa.md §§4–5.
//! These are the specified instruction test vectors, little-endian on the wire.
use crate::cl::{CfgBits, TileBuffer};
use crate::desc::{Attribute, ShaderFlags, ShaderStage, ShaderState, Vpm};
use crate::enums::{PrimitiveMode, ZClipMode};
use crate::job::{Color, Device, Encoder, Pass, Submission};
use crate::{Buffer, Error, Result, V3dMmio, V3dPhysAlloc};

pub const CS: [u64; 20] = [
    0x39c0_2184_bc03_f000, 0x39c0_2185_bc03_f040, 0x3981_b186_bb03_f000,
    0x3981_f186_bb03_f000, 0x5582_5206_bb10_6000, 0x5400_02ca_f514_7207,
    0x3bc0_030b_f500_32c7, 0x3bc0_02ca_f7a0_328b, 0x3800_3386_bb10_3000,
    0x3800_3386_bb14_3000, 0x3800_3386_bb30_3000, 0x3800_3386_bb2c_3000,
    0x3800_3386_bb28_3000, 0x3800_3386_bb24_3000, 0x3800_3386_bb2c_3000,
    0x3800_3186_bb03_f010, 0x3820_3186_bb03_f000, 0x3800_3186_bb03_f000,
    0x3800_3186_bb03_f000, 0x3800_3186_bb03_f000,
];

pub const VS: [u64; 24] = [
    0x39c0_2184_bc03_f000, 0x39c0_2185_bc03_f040, 0x39c0_218d_bc03_f080,
    0x39c0_218e_bc03_f0c0, 0x39c0_218f_bc03_f100, 0x39c0_2190_bc03_f140,
    0x3981_b186_bb03_f000, 0x3981_f186_bb03_f000, 0x5582_5206_bb10_6000,
    0x5400_02ca_f514_7207, 0x3800_218b_f503_f2c7, 0x3bc0_02ca_f7a0_328b,
    0x3800_3386_bb28_3000, 0x3800_3386_bb24_3000, 0x3800_3386_bb2c_3000,
    0x3800_3386_bb34_3000, 0x3800_3386_bb38_3000, 0x3800_3386_bb3c_3000,
    0x3800_3386_bb40_3000, 0x3800_3186_bb03_f010, 0x3820_3186_bb03_f000,
    0x3800_3186_bb03_f000, 0x3800_3186_bb03_f000, 0x3800_3186_bb03_f000,
];

pub const FS: [u64; 14] = [
    0x3901_6184_f903_f0c3, 0x3901_a185_0503_f005, 0x5501_c146_0514_4006,
    0x5502_0187_0518_4007, 0x5400_01c8_051c_4008, 0x5400_020a_3520_4146,
    0x3800_028b_352a_21c8, 0x3800_12c6_bb2e_2000, 0x3800_218a_f703_f28b,
    0x3800_3206_bb28_3000, 0x3820_3186_bb03_f000, 0x3800_3186_bb03_f000,
    0x3800_3186_bb03_f000, 0x3800_3186_bb03_f000,
];

fn stage<A: V3dPhysAlloc>(enc: &mut Encoder<'_, A>, words: &[u64], uniforms: u32) -> Result<ShaderStage> {
    let code: alloc::vec::Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    Ok(ShaderStage {
        code: enc.upload(&code, 8)?, uniforms, four_way: true, final_section: true,
        ..Default::default()
    })
}

/// The card specifies the TLBU uniform slot but leaves its RT0 value to
/// board bring-up. Supply it explicitly, even when testing a zero word.
pub fn triangle<M: V3dMmio, A: V3dPhysAlloc>(
    dev: &mut Device<M, A>, fb: Buffer, size: [u16; 2], pitch: u32, bgra: bool,
    tlbu: u32, timeout_us: u64,
) -> Result<Submission> {
    let [w, h] = size;
    if pitch < w as u32 * 4 || pitch as usize * h as usize > fb.size() {
        return Err(Error::InvalidField);
    }
    let surface = TileBuffer {
        address: fb.va(), height: h, stride: pitch, swap_rb: bgra, ..Default::default()
    };
    let colors = [Color::rgba8(surface, Some(0xff20_1008))];
    dev.render(&Pass { size, colors: &colors, depth: None, scanout: None }, 1, timeout_us, |enc| {
        let vertices: [f32; 18] = [
            -0.75, -0.75, 1., 0., 0., 1.,
             0.75, -0.75, 0., 1., 0., 1.,
             0.00,  0.75, 0., 0., 1., 1.,
        ];
        let bytes: alloc::vec::Vec<_> = vertices.into_iter().flat_map(f32::to_le_bytes).collect();
        let vb = enc.upload(&bytes, 16)?;
        // The QPU packs 12.4 fixed-point XY. CLE's clipper has its own 1/64 scale.
        let scales = [w as f32 * 8., -(h as f32) * 8., 0.5];
        let uniforms: alloc::vec::Vec<_> = scales.into_iter().flat_map(f32::to_le_bytes).collect();
        let coords = enc.upload(&uniforms, 4)?;
        let frag = enc.upload(&tlbu.to_le_bytes(), 4)?;
        let shader = ShaderState {
            flags: ShaderFlags { clipping: true, pixel_center_w: true, ..Default::default() },
            cs: stage(enc, &CS, coords)?, vs: stage(enc, &VS, coords)?, fs: stage(enc, &FS, frag)?,
            cs_vpm: Vpm { input_size: 2, output_size: 7, ..Default::default() },
            vs_vpm: Vpm { input_size: 6, output_size: 7, ..Default::default() },
            varyings: 4,
        };
        enc.viewport([0., 0., w as f32, h as f32], [0, 0, w, h])?;
        enc.bcl.cfg_bits(CfgBits { z_clip: ZClipMode::MinOneToOne, ..Default::default() })?;
        enc.bcl.color_write_masks(0);
        enc.bcl.blend_enables(0);
        enc.bcl.zero_all_flat_shade_flags();
        enc.bcl.zero_all_non_perspective_flags();
        enc.bcl.zero_all_centroid_flags();
        enc.shader(shader, &[
            Attribute { address: vb, components: 2, cs_values: 2, vs_values: 2,
                stride: 24, max_index: 2, ..Default::default() },
            Attribute { address: vb + 8, components: 4, vs_values: 4,
                stride: 24, max_index: 2, ..Default::default() },
        ])?;
        enc.bcl.vertex_array_prims(PrimitiveMode::Triangles, 3, 0);
        Ok(())
    })
}
