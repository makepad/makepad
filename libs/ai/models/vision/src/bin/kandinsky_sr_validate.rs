//! Offline validation of locally installed Kandinsky ImageSR 2.0 weights.
//!
//! Run on each device (enable `cuda,validate` on CUDA, `validate` on Metal).
//! The two device-named PNGs from each run are the inputs to `compare`.
//! `compare-vae` is informational and needs no GPU.
//!
//!     kandinsky_sr_validate run <transformer> <vae> <output-dir>
//!     kandinsky_sr_validate compare <cuda-dir> <metal-dir>
//!     kandinsky_sr_validate compare-vae <bundled-vae> <shared-flux-vae>

use makepad_ai_common::gpu::{gpu_device_available, gpu_download, gpu_pool_phase_end, gpu_upload};
use makepad_ai_flux::flux_vae::LoadedFluxVaeWeights;
use makepad_ai_loader::MlxDType;
use makepad_ai_vision::kandinsky_sr::{
    ksr_quantize, ksr_transformer_contract, pad_to_min_tile, tile_positions, KandinskySr, KsrImage,
    KsrScale, KsrTimestep, KSR_BLOCKS, KSR_DIM, KSR_GRID, KSR_PATCH_VEC, KSR_TILE, KSR_TIME_DIM,
};
use makepad_ai_vision::kandinsky_sr_model::{ksr_block, ksr_step, KsrWeights};
use makepad_ai_vision::kandinsky_sr_modules::{ksr_embed, ksr_out_layer, ksr_out_modulation_table, KsrLinear};
use makepad_ai_vision::kandinsky_sr_ref::{
    ref_block, ref_out_layer, ref_out_modulation, KsrOperands, RefBlock, RefLinear, RefRope,
};
use makepad_zune_png::makepad_zune_core::{bit_depth::BitDepth, colorspace::ColorSpace, options::EncoderOptions};
use makepad_zune_png::{PngDecoder, PngEncoder};
use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::Path;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Tensors = BTreeMap<String, Vec<f32>>;

/// Only widen the block under test, or the seven tensors outside the blocks.
fn oracle_tensors(weights: &KsrWeights, block: Option<usize>) -> Result<Tensors> {
    let prefix = block.map(|n| format!("visual_transformer_blocks.{n}."));
    let mut tensors = Tensors::new();
    for (name, spec) in ksr_transformer_contract(weights.config()) {
        let local = match &prefix {
            Some(prefix) => name.strip_prefix(prefix),
            None => (!name.starts_with("visual_transformer_blocks.")).then_some(name.as_str()),
        };
        let Some(local) = local else { continue };
        let bytes = weights.bytes(&name)?;
        let data = match spec.dtype {
            MlxDType::BF16 => bytes.chunks_exact(2)
                .map(|w| makepad_ai_common::bf16_to_f32(u16::from_le_bytes([w[0], w[1]]))).collect(),
            MlxDType::F32 => bytes.chunks_exact(4)
                .map(|w| f32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect(),
            other => return Err(format!("{name}: unsupported dtype {other:?}").into()),
        };
        tensors.insert(local.to_owned(), data);
    }
    Ok(tensors)
}

fn linear<'a>(tensors: &'a Tensors, key: &str) -> RefLinear<'a> {
    RefLinear { weight: &tensors[&format!("{key}.weight")], bias: Some(&tensors[&format!("{key}.bias")]) }
}

fn row(values: &[f32], index: usize, width: usize) -> &[f32] {
    &values[index * width..(index + 1) * width]
}

fn check_cosine(label: &str, got: &[f32], expected: &[f32]) -> bool {
    assert_eq!(got.len(), expected.len());
    let (mut dot, mut xx, mut yy) = (0.0, 0.0, 0.0);
    for (&x, &y) in got.iter().zip(expected) {
        let (x, y) = (f64::from(x), f64::from(y));
        dot += x * y;
        xx += x * x;
        yy += y * y;
    }
    let cosine = dot / (xx * yy).sqrt();
    println!("{label} cosine {cosine:.8} (minimum 0.999)");
    cosine.is_finite() && cosine >= 0.999
}

fn check_layers(sr: &KandinskySr, latent: &[f32], ops: KsrOperands) -> Result<bool> {
    let (model, w) = sr.transformer();
    let step = ksr_step(model, w, KsrTimestep::from_creativity(KsrScale::X1, 4)?)?;
    let i = step.timestep().index();
    let globals = oracle_tensors(w, None)?;
    let rope = RefRope::new(KSR_GRID);
    let embed = KsrLinear {
        key: "visual_embeddings.in_layer.weight",
        bytes: w.bytes("visual_embeddings.in_layer.weight")?,
        bias: &globals["visual_embeddings.in_layer.bias"],
        out: KSR_DIM,
    };
    let mut x = ksr_embed(latent, KSR_GRID, &embed, w.owner())?;
    let mut passed = true;
    for n in 0..KSR_BLOCKS {
        let y = ksr_block(model, w, &step, n, &x)?;
        if matches!(n, 0 | 24 | 49) {
            println!("Computing CPU reference for block {n}");
            let t = oracle_tensors(w, Some(n))?;
            let block = RefBlock {
                modulation_table: &t["visual_modulation_table"],
                xattn_bias_table: &t["xattn_bias_table"],
                to_query: linear(&t, "self_attention.to_query"),
                to_key: linear(&t, "self_attention.to_key"),
                to_value: linear(&t, "self_attention.to_value"),
                query_norm: &t["self_attention.query_norm.weight"],
                key_norm: &t["self_attention.key_norm.weight"],
                out_layer: linear(&t, "self_attention.out_layer"),
                ff_in: &t["feed_forward.in_layer.weight"],
                ff_out: &t["feed_forward.out_layer.weight"],
            };
            let expected = ref_block(
                &gpu_download(&x)?, &block, row(block.modulation_table, i, 6 * KSR_DIM),
                row(block.xattn_bias_table, i, KSR_DIM), &rope, ops,
            );
            passed &= check_cosine(&format!("block {n}"), &gpu_download(&y)?, &expected);
        }
        // Never feed an oracle output into the next check.
        x = y;
    }

    let time = row(&globals["time_embed_table"], i, KSR_TIME_DIM);
    let modulation = linear(&globals, "out_layer.modulation.out_layer");
    let expected_mod = ref_out_modulation(time, &modulation);
    let expected = ref_out_layer(&gpu_download(&x)?, &linear(&globals, "out_layer.out_layer"), &expected_mod, ops);
    let device_mod = ksr_out_modulation_table(time, modulation.weight, &globals["out_layer.modulation.out_layer.bias"])?;
    let out = KsrLinear {
        key: "out_layer.out_layer.weight",
        bytes: w.bytes("out_layer.out_layer.weight")?,
        bias: &globals["out_layer.out_layer.bias"],
        out: KSR_PATCH_VEC,
    };
    let y = ksr_out_layer(&x, &gpu_upload(&device_mod, 1, 2 * KSR_DIM)?, &out, w.owner())?;
    passed &= check_cosine("out layer", &gpu_download(&y)?, &expected);
    Ok(passed)
}

// Integer ramps and diagonal texture give both devices exactly the same RGB8 inputs.
fn pattern(side: usize) -> Vec<u8> {
    let wave = |x: usize, half: usize| (x % (2 * half)).abs_diff(half);
    let mut rgb = Vec::with_capacity(side * side * 3);
    for y in 0..side {
        for x in 0..side {
            let fine = wave(x * 3 + y * 5, 13);
            rgb.push((12 + 2 * wave(x, 87) + wave(y, 47) + fine) as u8);
            rgb.push((12 + 2 * wave(y, 87) + wave(x, 47) + fine) as u8);
            rgb.push((12 + wave(x + y, 137) + wave(x + side - y, 83) + fine) as u8);
        }
    }
    rgb
}

fn png(rgb: &[u8], side: usize) -> Result<Vec<u8>> {
    KsrImage::new(rgb, side, side, 3)?;
    let options = EncoderOptions::default().set_width(side).set_height(side)
        .set_depth(BitDepth::Eight).set_colorspace(ColorSpace::RGB);
    let mut bytes = Vec::new();
    PngEncoder::new(rgb, options).encode(&mut bytes).map_err(|e| format!("PNG encode: {e:?}"))?;
    Ok(bytes)
}

fn decode_png(bytes: &[u8], side: usize) -> Result<Vec<u8>> {
    let mut decoder = PngDecoder::new(Cursor::new(bytes));
    decoder.decode_headers()?;
    if decoder.dimensions() != Some((side, side)) || decoder.depth() != Some(BitDepth::Eight)
        || decoder.colorspace() != Some(ColorSpace::RGB)
    {
        return Err(format!("expected {side}x{side} RGB8 PNG").into());
    }
    Ok(decoder.decode_raw()?)
}

/// Compare against an integer-factor box downscale, retaining fractional pixel values.
fn psnr(reference: &[u8], side: usize, rgb: &[u8], factor: usize) -> f64 {
    let width = side * factor;
    assert_eq!(rgb.len(), width * width * 3);
    assert_eq!(reference.len(), side * side * 3);
    let mut squared = 0.0;
    for y in 0..side {
        for x in 0..side {
            let mut sum = [0u32; 3];
            for dy in 0..factor {
                for dx in 0..factor {
                    let p = ((y * factor + dy) * width + x * factor + dx) * 3;
                    for c in 0..3 {
                        sum[c] += u32::from(rgb[p + c]);
                    }
                }
            }
            for c in 0..3 {
                let delta = sum[c] as f64 / (factor * factor) as f64 - reference[(y * side + x) * 3 + c] as f64;
                squared += delta * delta;
            }
        }
    }
    10.0 * (255.0f64.powi(2) * reference.len() as f64 / squared).log10()
}

fn compare(cuda: &Path, metal: &Path) -> Result<bool> {
    let mut passed = true;
    for (case, minimum) in [("x1-c0", 45.0), ("x4-c4", 38.0)] {
        let a = decode_png(&fs::read(cuda.join(format!("cuda-{case}.png")))?, KSR_TILE)?;
        let b = decode_png(&fs::read(metal.join(format!("metal-{case}.png")))?, KSR_TILE)?;
        let db = psnr(&a, KSR_TILE, &b, 1);
        println!("CUDA vs Metal {case} PSNR {db:.3} dB (minimum {minimum})");
        passed &= db >= minimum;
    }
    Ok(passed)
}

/// Both axes have the same two overlap midlines on a square 3x3 grid.
fn seam_ratio(rgb: &[u8], side: usize, midlines: [usize; 2]) -> f64 {
    assert_eq!(rgb.len(), side * side * 3);
    let mut seams = 0u64;
    let mut total = 0u64;
    for y in 0..side {
        for x in 0..side {
            let p = (y * side + x) * 3;
            for (at, step) in [(x, 3), (y, side * 3)] {
                if at == 0 {
                    continue;
                }
                let gradient: u64 = (0..3).map(|c| u64::from(rgb[p + c].abs_diff(rgb[p + c - step]))).sum();
                total += gradient;
                if midlines.contains(&at) {
                    seams += gradient;
                }
            }
        }
    }
    // Per axis there are side-1 gaps per scanline, of which two are sampled.
    seams as f64 * (side - 1) as f64 / (total as f64 * midlines.len() as f64)
}

fn run(transformer: &Path, vae: &Path, dir: &Path) -> Result<bool> {
    if !gpu_device_available() {
        return Err("a CUDA or Metal device is required".into());
    }
    let (device, ops) = if cfg!(target_os = "macos") {
        ("metal", KsrOperands::F32)
    } else {
        ("cuda", KsrOperands::Bf16)
    };
    fs::create_dir_all(dir)?;
    let sr = KandinskySr::prepare_controlled(KsrWeights::load(transformer)?, vae, None, None)?;
    let upscale = |rgb: &[u8], side, scale: KsrScale, level| {
        println!("{device} {side}x{side} x{} creativity {level}", scale.factor());
        sr.upscale_controlled(rgb, side, side, scale, level, None, None)
    };

    let input = pattern(KSR_TILE);
    let image = KsrImage::new(&input, KSR_TILE, KSR_TILE, 3)?;
    let mut chw = pad_to_min_tile(image, KSR_TILE).crop(0, 0, KSR_TILE)?;
    for v in &mut chw {
        *v = *v * 2.0 - 1.0;
    }
    let latent = sr.encode_tile(&chw)?;
    gpu_pool_phase_end();
    let mut passed = check_layers(&sr, &latent, ops)?;
    gpu_pool_phase_end();
    let roundtrip = sr.decode_tile(&latent)?;
    gpu_pool_phase_end();
    let plane = KSR_TILE * KSR_TILE;
    assert_eq!(roundtrip.len(), 3 * plane);
    let mut previous = None;
    for level in 0..=8 {
        let rgb = upscale(&input, KSR_TILE, KsrScale::X1, level)?;
        KsrImage::new(&rgb, KSR_TILE, KSR_TILE, 3)?;
        let sum: u64 = rgb.iter().enumerate().map(|(i, &v)| {
            let baseline = ksr_quantize(roundtrip[(i % 3) * plane + i / 3]);
            u64::from(v.abs_diff(baseline))
        }).sum();
        println!("creativity {level} mean absolute difference from VAE {:.6}", sum as f64 / rgb.len() as f64);
        if let Some(last) = previous {
            if sum <= last {
                eprintln!("creativity {level} did not strictly increase the mean absolute difference");
                passed = false;
            }
        } else {
            fs::write(dir.join(format!("{device}-x1-c0.png")), png(&rgb, KSR_TILE)?)?;
        }
        previous = Some(sum);
    }

    let scale = KsrScale::X4;
    let side = scale.lq_tile();
    let input = pattern(side);
    let rgb = upscale(&input, side, scale, 4)?;
    let db = psnr(&input, side, &rgb, scale.factor());
    println!("x4 box-downscale PSNR {db:.3} dB (minimum 30)");
    passed &= db >= 30.0;
    let first = png(&rgb, KSR_TILE)?;
    fs::write(dir.join(format!("{device}-x4-c4.png")), &first)?;
    let identical = first == png(&upscale(&input, side, scale, 4)?, KSR_TILE)?;
    println!("x4 bit-equal PNGs: {identical}");
    passed &= identical;

    let wide = side + 2 * scale.stride();
    let positions = tile_positions(wide, side, scale.stride());
    let [a, b, c] = positions[..] else { return Err("expected three tiles per axis".into()) };
    let middle = |u, v| (u + side + v) * scale.factor() / 2;
    let tiled = upscale(&pattern(wide), wide, scale, 4)?;
    let ratio = seam_ratio(&tiled, wide * scale.factor(), [middle(a, b), middle(b, c)]);
    println!("3x3 seam / image gradient {ratio:.6} (maximum 1.2)");
    passed &= ratio <= 1.2;
    Ok(passed)
}

/// Compare the effective tensors after key remapping and FLUX's storage conversions.
fn compare_vae(bundled: &Path, shared: &Path) -> Result<()> {
    let a = LoadedFluxVaeWeights::load_diffusers(bundled)?;
    let b = LoadedFluxVaeWeights::load(shared)?;
    let mut equal = 0;
    for (name, &id) in &a.tensor_ids {
        let Some(&peer) = b.tensor_ids.get(name) else {
            println!("{name} absent from shared VAE");
            continue;
        };
        let left = a.ctx.tensor(id).ok_or("missing bundled tensor")?;
        let right = b.ctx.tensor(peer).ok_or("missing shared tensor")?;
        if left.ne == right.ne && left.desc.ty == right.desc.ty && a.ctx.tensor_data(id)? == b.ctx.tensor_data(peer)? {
            equal += 1;
        } else {
            println!("{name} differs");
        }
    }
    for name in b.tensor_ids.keys().filter(|name| !a.tensor_ids.contains_key(*name)) {
        println!("{name} absent from bundled VAE");
    }
    println!("{equal} equal loaded tensors, {} bundled, {} shared", a.tensor_ids.len(), b.tensor_ids.len());
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let passed = match args.as_slice() {
        [cmd, w, vae, dir] if cmd == "run" => run(Path::new(w), Path::new(vae), Path::new(dir))?,
        [cmd, a, b] if cmd == "compare" => compare(Path::new(a), Path::new(b))?,
        [cmd, a, b] if cmd == "compare-vae" => return compare_vae(Path::new(a), Path::new(b)),
        _ => return Err("usage: kandinsky_sr_validate run <transformer> <vae> <output-dir>\n\
                         or: kandinsky_sr_validate compare <cuda-dir> <metal-dir>\n\
                         or: kandinsky_sr_validate compare-vae <bundled-vae> <shared-flux-vae>".into()),
    };
    if !passed {
        return Err("Kandinsky ImageSR validation failed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_and_box_psnr() {
        let input = pattern(8);
        let mut enlarged = Vec::new();
        for row in input.chunks_exact(8 * 3) {
            for _ in 0..4 {
                for pixel in row.chunks_exact(3) {
                    enlarged.extend_from_slice(&pixel.repeat(4));
                }
            }
        }
        let bytes = png(&enlarged, 32).unwrap();
        assert_eq!(decode_png(&bytes, 32).unwrap(), enlarged);
        assert!(decode_png(&bytes, 16).is_err());
        assert_eq!(psnr(&input, 8, &enlarged, 4), f64::INFINITY);
        assert!((psnr(&[0; 3], 1, &[1; 3], 1) - 48.1308).abs() < 0.0001);
    }

    #[test]
    fn seam_gradient_and_layer_cosine() {
        let ramp: Vec<u8> = (0..64).flat_map(|i| [i / 8 + i % 8; 3]).collect();
        assert_eq!(seam_ratio(&ramp, 8, [2, 6]), 1.0);
        let step: Vec<u8> = (0..64).flat_map(|i| [u8::from(i % 8 >= 2); 3]).collect();
        assert_eq!(seam_ratio(&step, 8, [2, 6]), 3.5);
        assert!(check_cosine("parallel", &[1.0, 2.0], &[2.0, 4.0]));
        assert!(!check_cosine("orthogonal", &[1.0, 0.0], &[0.0, 1.0]));
        assert!(!check_cosine("invalid", &[f32::NAN], &[1.0]));
    }
}
