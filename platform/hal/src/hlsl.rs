//! `PipelineCreate`'s code payload for dialect::HLSL: the one HLSL source Cx's shader compiler
//! emitted (`vertex_main` for vs_5_0, `pixel_main` for ps_5_0; registers as
//! platform/shader/src/shader_ir_hlsl.rs documents) and the resource facts D3D11 needs from the
//! compile, which HLSL text does not state in a form the HAL may parse: each texture's shape
//! (the shader-resource-view dimension its declaration takes) and each sampler's state.
//! The payload can also carry direct SM5 bytecode alongside the source used by FXC.

use crate::spirv::SpirvSampler;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HlslPipeline {
    pub source: String,
    /// Texture shapes in register order (t0..): 0 = 2D, 1 = cube, 2 = array, 3 = depth,
    /// 4 = depth array, 5 = uint, 7 = volume.
    pub textures: Vec<u32>,
    /// Sampler states in register order (s0..).
    pub samplers: Vec<SpirvSampler>,
}

const MAGIC: u32 = 0x3253_4c48; // "HLS2": sampler anisotropy is included.

// An optional envelope. The final section is the existing draw payload or UTF-8
// compute source, so both a device reset and bytecode rejection retain the fallback.
const STAGES: &[u8; 4] = b"DXB\xff";

fn envelope(stages: &[&[u8]], fallback: &[u8]) -> Vec<u8> {
    let mut bytes = STAGES.to_vec();
    for stage in stages { bytes.extend_from_slice(&(stage.len() as u64).to_le_bytes()); }
    for stage in stages { bytes.extend_from_slice(stage); }
    bytes.extend_from_slice(fallback);
    bytes
}

fn split_stages<const N: usize>(bytes: &[u8]) -> Result<([&[u8]; N], &[u8]), String> {
    let mut stages = [&[][..]; N];
    let Some(rest) = bytes.strip_prefix(STAGES) else { return Ok((stages, bytes)) };
    let (lengths, mut data) = rest.split_at_checked(N * 8).ok_or("truncated DXBC stage directory")?;
    for (stage, len) in stages.iter_mut().zip(lengths.chunks_exact(8)) {
        let n = usize::try_from(u64::from_le_bytes(len.try_into().unwrap())).map_err(|_| "invalid DXBC stage size")?;
        (*stage, data) = data.split_at_checked(n).ok_or("truncated DXBC stage")?;
    }
    Ok((stages, data))
}

pub fn encode_compute_with_dxbc(source: &str, compute: &[u8]) -> Vec<u8> {
    envelope(&[compute], source.as_bytes())
}

/// Build the D3D11 compute payload from the same IR and layout used to generate `source`.
#[cfg(windows)]
pub fn encode_compute_ir(source: &str, ir: &makepad_shader::shader_ir::IrModule, entry: makepad_shader::shader_ir::FuncId,
    layout: &makepad_shader::shader_ir_compute::ComputeLayout) -> Vec<u8> {
    let code = makepad_shader::DxbcLayout::compute(layout).and_then(|bindings| makepad_shader::ir_to_dxbc(ir, entry, &bindings));
    match code {
        Ok(cs) => encode_compute_with_dxbc(source, &cs),
        Err(_) => source.as_bytes().to_vec(),
    }
}

pub fn decode_compute(bytes: &[u8]) -> Result<(&str, &[u8]), String> {
    let ([cs], source) = split_stages(bytes)?;
    Ok((std::str::from_utf8(source).map_err(|_| "invalid HLSL compute source")?, cs))
}

impl HlslPipeline {
    /// Build a regular draw payload from the IR which produced its HLSL fallback.
    #[cfg(windows)]
    pub fn encode_draw_ir(&self, output: &makepad_shader::shader_output::ShaderOutput,
        types: &impl makepad_shader::shader_types::ShaderTypes) -> Vec<u8> {
        match makepad_shader::shader_ir_dxbc::dxbc_draw(output, types) {
            Ok((vs, ps)) => self.encode_with_dxbc(&vs, &ps),
            Err(_) => self.encode(),
        }
    }

    pub fn encode_with_dxbc(&self, vertex: &[u8], pixel: &[u8]) -> Vec<u8> {
        envelope(&[vertex, pixel], &self.encode())
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut words = vec![MAGIC, self.textures.len() as u32, self.samplers.len() as u32, self.source.len() as u32];
        words.extend_from_slice(&self.textures);
        for s in &self.samplers {
            words.extend([s.filter, s.address, u32::from(s.compare), u32::from(s.pixel), s.anisotropy]);
        }
        let mut bytes: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        bytes.extend_from_slice(self.source.as_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        Self::decode_with_dxbc(bytes).map(|(pipeline, _)| pipeline)
    }

    pub fn decode_with_dxbc(bytes: &[u8]) -> Result<(Self, [&[u8]; 2]), String> {
        let (stages, bytes) = split_stages(bytes)?;
        let word = |i: usize| bytes.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
        if word(0) != Some(MAGIC) {
            return Err("invalid HAL HLSL payload header".into());
        }
        let (nt, ns, nsrc) = (word(1).unwrap_or(0) as usize, word(2).unwrap_or(0) as usize, word(3).unwrap_or(0) as usize);
        let head = ns.checked_mul(5).and_then(|n| n.checked_add(nt)).and_then(|n| n.checked_add(4)).ok_or("invalid HAL HLSL payload lengths")?;
        if head.checked_mul(4).and_then(|n| n.checked_add(nsrc)) != Some(bytes.len()) {
            return Err("invalid HAL HLSL payload lengths".into());
        }
        let textures: Vec<u32> = (4..4 + nt).map(|i| word(i).unwrap()).collect();
        if textures.iter().any(|t| !matches!(*t, 0..=5 | crate::TEXTURE_SHAPE_3D)) {
            return Err("invalid HLSL texture shape".into());
        }
        let mut samplers = Vec::with_capacity(ns);
        for k in 0..ns {
            let at = 4 + nt + k * 5;
            let s = [word(at).unwrap(), word(at + 1).unwrap(), word(at + 2).unwrap(), word(at + 3).unwrap(), word(at + 4).unwrap()];
            if s[0] > 1 || s[1] > 3 || s[2] > 1 || s[3] > 1 || s[4] == 0 {
                return Err("invalid HLSL sampler".into());
            }
            samplers.push(SpirvSampler { filter: s[0], address: s[1], compare: s[2] != 0, pixel: s[3] != 0, anisotropy: s[4] });
        }
        let source = std::str::from_utf8(&bytes[head * 4..]).map_err(|_| "HLSL source is not UTF-8")?.to_owned();
        Ok((Self { source, textures, samplers }, stages))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_round_trips() {
        let p = HlslPipeline {
            source: "float4 pixel_main() : SV_TARGET0 { return 1; }".into(),
            textures: vec![0, 1, 2, 3, crate::TEXTURE_SHAPE_3D],
            samplers: vec![
                SpirvSampler { filter: 1, address: 1, compare: true, pixel: false, anisotropy: 1 },
                SpirvSampler { filter: 1, address: 0, compare: false, pixel: false, anisotropy: 16 },
            ],
        };
        let decoded = HlslPipeline::decode(&p.encode()).unwrap();
        assert_eq!(decoded, p);
        assert!(HlslPipeline::decode(&p.encode()[..10]).is_err());
        use crate::backend::exec::{check_sampled_shapes, PipeStatus};
        let mut device = crate::HalInfo { backend: crate::backend_id::D3D11, ..Default::default() };
        let layout = |info: &crate::HalInfo| check_sampled_shapes(info, decoded.textures.iter().copied());
        assert!(matches!(layout(&device), Err(PipeStatus::Unsupported("volume textures aren't available on D3D11 yet"))));
        assert!(check_sampled_shapes(&device, [0, 1, 2, 3].into_iter()).is_ok(), "2D, cube, array and depth layouts still work");
        device.volume_formats = 1 << crate::format::R8;
        device.max_volume_dimension = 32;
        assert!(layout(&device).is_ok(), "advertised volume support admits the same reflected layout");
    }
}

#[cfg(test)]
mod dxbc_tests {
    use super::*;

    #[test]
    fn direct_stages_preserve_the_fallback_and_reject_bad_lengths() {
        let p = HlslPipeline { source: "source".into(), textures: vec![1], samplers: Vec::new() };
        let draw = p.encode_with_dxbc(b"vertex", b"pixel");
        assert_eq!(HlslPipeline::decode_with_dxbc(&draw).unwrap(), (p.clone(), [&b"vertex"[..],&b"pixel"[..]]));
        assert_eq!(HlslPipeline::decode(&draw).unwrap(),p);
        assert!(HlslPipeline::decode(&draw[..draw.len()-1]).is_err());
        let mut bad = draw.clone();
        bad[4..12].fill(255);
        assert!(HlslPipeline::decode_with_dxbc(&bad).is_err());
        let old = p.encode();
        assert_eq!(HlslPipeline::decode_with_dxbc(&old).unwrap().1,[&[][..],&[][..]]);
        let compute = encode_compute_with_dxbc("kernel",b"compute");
        assert_eq!(decode_compute(&compute).unwrap(),("kernel",&b"compute"[..]));
        assert_eq!(decode_compute(b"legacy").unwrap(),("legacy",&[][..]));
        assert!(decode_compute(&compute[..8]).is_err());
    }
}
