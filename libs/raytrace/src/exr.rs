//! High-dynamic-range OpenEXR export (beauty + auxiliary AOV layers) and EXR
//! equirectangular HDRI environment-map loading, built directly on `makepad-openexr`.

use crate::env_map::EnvironmentMap;
use makepad_openexr::{Compression, ExrChannel, ExrImage, ExrPart, SampleBuffer};
use std::path::Path;

/// Linear HDR beauty and optional auxiliary AOV layers for multi-channel OpenEXR export.
#[derive(Clone, Debug, Default)]
pub struct AovBuffers<'a> {
    /// Linear scene-referred RGB beauty pixels (`width * height`).
    pub beauty: &'a [[f32; 3]],
    /// Optional linear surface albedo AOV (`width * height`).
    pub albedo: Option<&'a [[f32; 3]]>,
    /// Optional world-space shading normal AOV (`width * height`).
    pub normal: Option<&'a [[f32; 3]]>,
    /// Optional camera-forward depth AOV (`width * height`, `-1` on miss).
    pub depth: Option<&'a [f32]>,
}

/// Convert a flat RGBA32F GPU capture buffer (4 floats per pixel) into linear `[f32; 3]`
/// RGB pixels. When `divide_by_alpha` is true (e.g. `CaptureKind::Accum`), each pixel's
/// RGB sum is divided by `max(alpha, 1.0)`.
pub fn rgba32f_to_rgb(rgba: &[f32], divide_by_alpha: bool) -> Vec<[f32; 3]> {
    let mut out = Vec::with_capacity(rgba.len() / 4);
    for px in rgba.chunks_exact(4) {
        let scale = if divide_by_alpha && px[3] > 0.0 { 1.0 / px[3] } else { 1.0 };
        let clean = |v: f32| if v.is_finite() { v * scale } else { 0.0 };
        out.push([clean(px[0]), clean(px[1]), clean(px[2])]);
    }
    out
}

/// Split a `CaptureKind::NormalDepthAov` RGBA32F capture into separate normal `[f32; 3]`
/// and depth `f32` slices.
pub fn split_normal_depth_rgba32f(rgba: &[f32]) -> (Vec<[f32; 3]>, Vec<f32>) {
    let n = rgba.len() / 4;
    let mut normals = Vec::with_capacity(n);
    let mut depths = Vec::with_capacity(n);
    for px in rgba.chunks_exact(4) {
        let clean = |v: f32| if v.is_finite() { v } else { 0.0 };
        normals.push([clean(px[0]), clean(px[1]), clean(px[2])]);
        depths.push(if px[3].is_finite() { px[3] } else { -1.0 });
    }
    (normals, depths)
}

/// Encode linear HDR RGB pixels (`width * height`) into a ZIP-compressed float32 OpenEXR byte buffer.
pub fn encode_rgb_exr(width: usize, height: usize, linear_rgb: &[[f32; 3]]) -> Result<Vec<u8>, String> {
    encode_aov_exr(
        width,
        height,
        &AovBuffers {
            beauty: linear_rgb,
            albedo: None,
            normal: None,
            depth: None,
        },
    )
}

/// Write linear HDR RGB pixels (`width * height`) to a ZIP-compressed float32 OpenEXR file.
pub fn write_rgb_exr(
    path: impl AsRef<Path>,
    width: usize,
    height: usize,
    linear_rgb: &[[f32; 3]],
) -> Result<(), String> {
    let bytes = encode_rgb_exr(width, height, linear_rgb)?;
    std::fs::write(path, bytes).map_err(|e| format!("failed to write EXR: {e}"))
}

/// Encode linear HDR beauty and optional Albedo / Normal / Depth AOV layers into a
/// single ZIP-compressed float32 OpenEXR byte buffer.
pub fn encode_aov_exr(width: usize, height: usize, aovs: &AovBuffers<'_>) -> Result<Vec<u8>, String> {
    let count = width
        .checked_mul(height)
        .ok_or_else(|| "EXR image dimensions overflow".to_string())?;
    if count == 0 {
        return Err("EXR image dimensions must be non-zero".to_string());
    }
    if aovs.beauty.len() != count {
        return Err(format!(
            "EXR beauty buffer length {} does not match {}x{}",
            aovs.beauty.len(),
            width,
            height
        ));
    }

    let push_rgb = |channels: &mut Vec<ExrChannel>, prefix: &str, data: &[[f32; 3]]| {
        let mut r = Vec::with_capacity(count);
        let mut g = Vec::with_capacity(count);
        let mut b = Vec::with_capacity(count);
        for px in data {
            r.push(if px[0].is_finite() { px[0] } else { 0.0 });
            g.push(if px[1].is_finite() { px[1] } else { 0.0 });
            b.push(if px[2].is_finite() { px[2] } else { 0.0 });
        }
        let (rn, gn, bn) = if prefix.is_empty() {
            ("R".to_string(), "G".to_string(), "B".to_string())
        } else {
            (format!("{prefix}.R"), format!("{prefix}.G"), format!("{prefix}.B"))
        };
        channels.push(ExrChannel::float(bn, b));
        channels.push(ExrChannel::float(gn, g));
        channels.push(ExrChannel::float(rn, r));
    };

    let mut channels = Vec::with_capacity(10);
    push_rgb(&mut channels, "", aovs.beauty);

    if let Some(albedo) = aovs.albedo {
        if albedo.len() != count {
            return Err(format!(
                "EXR albedo buffer length {} does not match {}x{}",
                albedo.len(),
                width,
                height
            ));
        }
        push_rgb(&mut channels, "albedo", albedo);
    }

    if let Some(normal) = aovs.normal {
        if normal.len() != count {
            return Err(format!(
                "EXR normal buffer length {} does not match {}x{}",
                normal.len(),
                width,
                height
            ));
        }
        let mut nx = Vec::with_capacity(count);
        let mut ny = Vec::with_capacity(count);
        let mut nz = Vec::with_capacity(count);
        for n in normal {
            nx.push(if n[0].is_finite() { n[0] } else { 0.0 });
            ny.push(if n[1].is_finite() { n[1] } else { 0.0 });
            nz.push(if n[2].is_finite() { n[2] } else { 0.0 });
        }
        channels.push(ExrChannel::float("normal.X", nx));
        channels.push(ExrChannel::float("normal.Y", ny));
        channels.push(ExrChannel::float("normal.Z", nz));
    }

    if let Some(depth) = aovs.depth {
        if depth.len() != count {
            return Err(format!(
                "EXR depth buffer length {} does not match {}x{}",
                depth.len(),
                width,
                height
            ));
        }
        let z: Vec<f32> = depth
            .iter()
            .map(|&d| if d.is_finite() { d } else { -1.0 })
            .collect();
        channels.push(ExrChannel::float("Z", z));
    }

    // OpenEXR requires channel descriptors in ascending ASCII lexicographical order.
    channels.sort_by(|a, b| a.name.cmp(&b.name));

    let part = ExrPart::new(None, width, height, Compression::Zip, channels);
    let image = ExrImage::single(part);
    makepad_openexr::write_to_vec(&image).map_err(|e| format!("EXR encode failed: {e}"))
}

/// Write linear HDR beauty and optional Albedo / Normal / Depth AOV layers to a
/// ZIP-compressed float32 OpenEXR file.
pub fn write_aov_exr(
    path: impl AsRef<Path>,
    width: usize,
    height: usize,
    aovs: &AovBuffers<'_>,
) -> Result<(), String> {
    let bytes = encode_aov_exr(width, height, aovs)?;
    std::fs::write(path, bytes).map_err(|e| format!("failed to write EXR: {e}"))
}

fn channel_to_f32(ch: &ExrChannel) -> Vec<f32> {
    match &ch.samples {
        SampleBuffer::Float(v) => v.clone(),
        SampleBuffer::Half(v) => v.iter().map(|h| h.to_f32()).collect(),
        SampleBuffer::Uint(v) => v.iter().map(|&u| u as f32).collect(),
    }
}

/// Decode an equirectangular OpenEXR HDRI image from raw bytes into an [`EnvironmentMap`].
/// Supports `R`/`G`/`B` float or half channels (or monochrome `Y`).
pub fn load_env_exr_bytes(bytes: &[u8]) -> Result<EnvironmentMap, String> {
    let image = makepad_openexr::read_from_slice(bytes)
        .map_err(|e| format!("EXR decode failed: {e}"))?;
    let part = image
        .parts
        .first()
        .ok_or_else(|| "EXR contains no image parts".to_string())?;
    let width = part.width().map_err(|e| format!("EXR width: {e}"))?;
    let height = part.height().map_err(|e| format!("EXR height: {e}"))?;
    let count = width
        .checked_mul(height)
        .ok_or_else(|| "EXR dimensions overflow".to_string())?;
    if count == 0 {
        return Err("EXR image is empty".to_string());
    }

    let find = |name: &str| {
        part.channels
            .iter()
            .find(|c| c.name == name)
            .or_else(|| part.channels.iter().find(|c| c.name.ends_with(&format!(".{name}"))))
    };

    let (r, g, b) = if let (Some(cr), Some(cg), Some(cb)) = (find("R"), find("G"), find("B")) {
        (channel_to_f32(cr), channel_to_f32(cg), channel_to_f32(cb))
    } else if let Some(cy) = find("Y") {
        let y = channel_to_f32(cy);
        (y.clone(), y.clone(), y)
    } else {
        return Err("EXR environment map must contain R/G/B or Y channels".to_string());
    };

    if r.len() != count || g.len() != count || b.len() != count {
        return Err("EXR channel sample count does not match data window".to_string());
    }

    let clean = |v: f32| if v.is_finite() && v > 0.0 { v } else { 0.0 };
    let mut texels = Vec::with_capacity(count);
    for i in 0..count {
        texels.push([clean(r[i]), clean(g[i]), clean(b[i])]);
    }
    Ok(EnvironmentMap { width, height, texels })
}

/// Load an equirectangular OpenEXR HDRI environment map from disk.
pub fn load_env_exr(path: impl AsRef<Path>) -> Result<EnvironmentMap, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("failed to read EXR: {e}"))?;
    load_env_exr_bytes(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_map::EnvironmentLight;

    #[test]
    fn hdr_rgb_exr_round_trips_above_unit_radiance_into_environment_light() {
        let (w, h) = (16, 8);
        let mut pixels = vec![[0.25f32, 0.5, 1.0]; w * h];
        // Bright HDR light patch > 1.0 (must survive round-trip unclamped!).
        pixels[2 * w + 7] = [42.5, 18.25, 3.75];
        pixels[5 * w + 12] = [120.0, 95.5, 60.0];

        let bytes = encode_rgb_exr(w, h, &pixels).expect("encode HDR EXR");
        let env_map = load_env_exr_bytes(&bytes).expect("decode HDR EXR");
        assert_eq!(env_map.width, w);
        assert_eq!(env_map.height, h);
        for (a, b) in pixels.iter().zip(&env_map.texels) {
            assert!((a[0] - b[0]).abs() < 1.0e-5 && (a[1] - b[1]).abs() < 1.0e-5 && (a[2] - b[2]).abs() < 1.0e-5);
        }
        // Build an EnvironmentLight directly from the decoded EXR HDRI.
        let light = EnvironmentLight::new(env_map).expect("EnvironmentLight from EXR");
        let (_d, pdf) = light.sample((0.37, 0.61));
        assert!(pdf > 0.0 && pdf.is_finite());
    }

    #[test]
    fn multi_channel_aov_exr_preserves_beauty_albedo_normal_and_depth() {
        let (w, h) = (8, 4);
        let n = w * h;
        let beauty = vec![[2.5f32, 1.25, 0.5]; n];
        let albedo = vec![[0.8f32, 0.2, 0.1]; n];
        let normal = vec![[0.0f32, 1.0, 0.0]; n];
        let depth: Vec<f32> = (0..n).map(|i| 1.5 + i as f32 * 0.25).collect();

        let bytes = encode_aov_exr(
            w,
            h,
            &AovBuffers {
                beauty: &beauty,
                albedo: Some(&albedo),
                normal: Some(&normal),
                depth: Some(&depth),
            },
        )
        .expect("encode AOV EXR");

        let img = makepad_openexr::read_from_slice(&bytes).expect("decode AOV EXR");
        let part = &img.parts[0];
        let names: Vec<&str> = part.channels.iter().map(|c| c.name.as_str()).collect();
        for expected in ["R", "G", "B", "albedo.R", "albedo.G", "albedo.B", "normal.X", "normal.Y", "normal.Z", "Z"] {
            assert!(names.contains(&expected), "missing AOV channel {expected} in {names:?}");
        }
        let z_ch = part.channels.iter().find(|c| c.name == "Z").unwrap();
        let z_vals = channel_to_f32(z_ch);
        assert!((z_vals[7] - depth[7]).abs() < 1.0e-6);
    }
}
