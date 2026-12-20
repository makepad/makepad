//! Linear skin reflectance, facial colour zones, corneal optics and
//! deterministic pigment, pore and roughness maps. All inputs are procedural.
#![forbid(unsafe_code)]

use super::anatomy::bell;
use super::params::{Color, EyeSpec, HumanoidLod, HumanoidSpec, SkinSpec};
use crate::character::hex;
use crate::character_mesh::smooth01;
use crate::{mesh, GlbOptics, RgbaImage, SurfaceChannel, SurfaceLayer, SurfaceMaterial};
use crate::transform::{lerp, mul};
use makepad_csg_math::portable::PortableFloat;
use std::f64::consts::TAU;

pub(super) struct Palette {
    pub skin: u32,
    pub face: u32,
    pub nail: u32,
    pub lip: u32,
    pub eye: u32,
    pub shadow: u32,
    pub brow: u32,
    pub lash: u32,
}

pub(super) fn noise(x: u32, y: u32) -> f64 {
    let n = x.wrapping_mul(0x9e37_79b9) ^ y.wrapping_mul(0x5c4d_d129);
    let n = (n ^ (n >> 16)).wrapping_mul(0x7feb_352d);
    let n = (n ^ (n >> 15)).wrapping_mul(0x846c_a68b);
    (n ^ (n >> 16)) as f64 / u32::MAX as f64
}

pub(super) fn encode(c: Color, alpha: f64) -> [u8; 4] {
    let [r, g, b] = c.map(|x| {
        let v = x.clamp(0., 1.);
        let y = if v < 0.0031308 { 12.92 * v } else { 1.055 * v.ppowf(1. / 2.4) - 0.055 };
        (255. * y).round() as u8
    });
    [r, g, b, (alpha * 255.).round() as u8]
}

pub(super) fn channel(m: &mut SurfaceMaterial, ch: SurfaceChannel, name: &str, width: u32, height: u32, pixels: Vec<u8>) {
    m.channels.insert(ch, vec![SurfaceLayer::new(name, RgbaImage { width, height, pixels })]);
}

pub(super) fn solid(c: Color, roughness: f64) -> SurfaceMaterial {
    SurfaceMaterial { base_color: [c[0], c[1], c[2], 1.], roughness, ..SurfaceMaterial::default() }
}

fn reflectance(s: &SkinSpec) -> Color {
    if let Some(color) = s.color { return color; }
    let m = s.melanin;
    // The red channel is attenuated more slowly than blue in deeper tones.
    let warm = s.warmth;
    let blood = s.redness - 0.36;
    [
        0.691 * (-2.43 * m).pexp() * (1. + 0.064 * warm + 0.082 * blood),
        0.441 * (-2.81 * m).pexp() * (1. + 0.038 * warm - 0.146 * blood),
        0.343 * (-2.91 * m).pexp() * (1. - 0.196 * warm - 0.106 * blood),
    ].map(|c| c.clamp(0., 1.))
}

fn skin_map(s: &SkinSpec, size: u32, facial: bool) -> SurfaceMaterial {
    let base = reflectance(s);
    let mut mat = solid([1.; 3], 1.);
    mat.optics = GlbOptics { subsurface: s.subsurface * 0.19, subsurface_color: [1., 0.34, 0.19], ..Default::default() };
    mat.normal_scale = 0.21 + s.pores * 0.513;
    mat.occlusion_strength = 0.74;
    let pixels = (size * size) as usize;
    let mut albedo = Vec::with_capacity(4 * pixels);
    let mut normal = Vec::with_capacity(4 * pixels);
    let mut orm = Vec::with_capacity(4 * pixels);
    let dot_size = (size / 74).max(3);
    for j in 0..size {
        if j % 8 == 0 { mesh::pace(); }
        let y = 224. * (1. - (j as f64 + 0.5) / size as f64);
        for i in 0..size {
            let x = (224. * ((i as f64 + 0.5) / size as f64 - 0.5)).abs();
            let seed = noise(i, j);
            let pore = seed.powi(6) * (0.32 + s.pores * 0.68);
            let mottling = (noise((i + j) / 5, (size + i - j) / 5) + noise(i / 7 + 159, j / 7) - 1.) * 0.65;
            let mut oil = 0.;
            let mut blush = 0.;
            let mut pigment = 0.;
            let mut shadow = 0.;
            if facial {
                let cheek = bell(x, 42., 33.) * bell(y, 83., 31.);
                let nose = bell(x, 0., 19.) * bell(y, 79., 29.);
                let socket = bell(x, 32., 25.) * bell(y, 109., 20.);
                let brow = bell(x, 29., 39.) * bell(y, 137., 25.);
                blush = (0.171 + s.redness * 0.71) * (cheek + 0.69 * nose);
                oil = (0.81 * nose + 0.45 * brow + 0.48 * bell(x, 0., 15.) * bell(y, 101., 33.)).min(1.);
                let field = bell(y, 87., 34.) * (0.45 + 0.55 * bell(x, 32., 44.));
                let (a, b) = (i / dot_size, j / dot_size);
                let freckle = noise(a + 728, b);
                if freckle < s.freckles * field {
                    let dx = (i % dot_size) as f64 / dot_size as f64 - 0.204 - 0.565 * noise(a, b + 51);
                    let dy = (j % dot_size) as f64 / dot_size as f64 - 0.204 - 0.565 * noise(a + 43, b);
                    let spot = 0.166 + 0.162 * noise(a, b + 760);
                    pigment = smooth01(spot, 0.04, (dx * dx + dy * dy).sqrt()) * (0.142 + 0.38 * noise(a, b));
                }
                let line = (y * 2.07 + 0.0031 * x * x + 0.18 * mottling).psin();
                let forehead = line.max(0.).powi(8) * bell(y, 151., 16.) * bell(x, 0., 62.);
                let corner = (0.39 * (x - 47.) - 0.55 * (106. - y) + 0.074 * mottling).psin();
                let lines = corner.max(0.).powi(10) * bell(y, 109., 16.) * bell(x, 55., 12.);
                let wrinkle = s.age.powi(2) * (forehead + 2.8 * lines);
                let temple = smooth01(48., 68., x) * bell(y, 117., 61.);
                let hollow = bell(x, 41., 31.) * bell(y, 57., 20.);
                shadow = 0.186 * socket + 0.124 * wrinkle + 0.078 * bell(y, 0., 12.)
                    + 0.129 * temple + (0.057 + 0.087 * s.age) * hollow;
            }
            let tone = (1. + (seed - 0.5) * 0.034 + mottling * 0.023 - 0.063 * pore - pigment - shadow).max(0.);
            let warmth = 1. + 0.045 * s.subsurface;
            let color = [base[0] * warmth * (1. + 0.15 * blush), base[1] * (1. - 0.49 * blush), base[2] * (1. - 0.38 * blush)];
            albedo.extend(encode(mul(color, tone), 1.));
            let bump = |n: f64| (128. + (seed - n) * (19. + 12. * s.age)).round() as u8;
            normal.extend([bump(noise((i + 1) % size, j)), bump(noise(i, (j + 1) % size)), 253, 255]);
            let roughness = (s.roughness + 0.069 * (pore - 0.14) - 0.082 * oil + 0.04 * s.age + 0.031).clamp(0.13, 1.);
            orm.extend([((1. - 0.16 * pore - shadow) * 255.) as u8, (roughness * 255.) as u8, 0, 255]);
        }
    }
    channel(&mut mat, SurfaceChannel::BaseColor, "complexion", size, size, albedo);
    channel(&mut mat, SurfaceChannel::Normal, "pores", size, size, normal);
    channel(&mut mat, SurfaceChannel::MetallicRoughness, "sebum", size, size, orm.clone());
    channel(&mut mat, SurfaceChannel::Occlusion, "cavities", size, size, orm);
    mat
}

/// An eye patch spans 34 mm in both directions. Fibres vary in radius,
/// angle, curvature and tint with a narrow darker annulus at the limbus.
fn eye_map(e: &EyeSpec, size: u32) -> SurfaceMaterial {
    let mut mat = solid([1.; 3], 0.06);
    mat.shading = Some(makepad_gltf::GlbShading { clearcoat: 0.46, ..Default::default() });
    mat.optics.ior = 1.376;
    mat.optics.clearcoat_roughness = 0.04;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    let pupil = 0.269 + 0.414 * e.pupil;
    for j in 0..size {
        if j % 16 == 0 { mesh::pace(); }
        let coord = |i| ((i as f64 + 0.5) / size as f64 - 0.5) * 34. / 6.41;
        let y = coord(j);
        for i in 0..size {
            let x = coord(i);
            let r = (x * x + y * y).sqrt();
            let mut color = lerp([0.198, 0.128, 0.121], [0.456, 0.457, 0.444], e.clarity);
            let corner = smooth01(1., 2.53, r);
            color = lerp(color, [0.29, 0.133, 0.129], corner * 0.83);
            if r < 1.058 {
                let theta = y.patan2(x);
                let phase = theta + 0.015 * (r * 11. + theta * 5.).psin();
                let angle = ((phase / TAU + 0.5).rem_euclid(1.) * 223.) as u32;
                let ray = (phase * 91. + 2. * r).psin() * 0.21 + 0.66 * (noise(angle, 130) - 0.5)
                    + 0.25 * (phase * 37. - r * 9.).psin() + 0.19 * (phase * 21. + r * 3.).psin() + 0.11 * noise(i, j);
                let collarette = bell(r, pupil + 0.112 + 0.042 * (13. * theta).psin(), 0.155);
                let limbus = (0.458 + 0.529 * e.limbal_ring) * smooth01(0.706, 0.937, r);
                let mut iris = mul(e.iris, (1.24 + ray + 0.51 * y).max(0.1) * (1. - limbus));
                iris = lerp(iris, [0.359, 0.157, 0.048], collarette * 0.34);
                iris = lerp([0.005, 0.004, 0.006], iris, smooth01(pupil - 0.026, pupil + 0.035, r));
                color = lerp(iris, color, smooth01(0.964, 1.046, r));
            }
            let glint = |a: f64, b: f64, width: f64| bell((x - a).phypot(y - b), 0., width);
            let occlusion = 0.29 + 0.71 * smooth01(-0.69, 0.375, y);
            color = lerp(mul(color, occlusion), [1., 0.985, 0.945],
                glint(0.312, -0.234, 0.212) + 0.47 * glint(-0.509, 0.276, 0.118));
            pixels.extend(encode(color, 1.));
        }
    }
    channel(&mut mat, SurfaceChannel::BaseColor, "iris", size, size, pixels);
    mat
}

/// UV rows follow the vermilion border and the mouth seam. Short creases
/// fan away from the seam with a softer, glossier cushion on the lower lip.
fn lip_map(lip: Color, skin: Color, width: u32) -> SurfaceMaterial {
    let height = width / 3;
    let mut mat = solid([1.; 3], 1.);
    mat.normal_scale = 0.317;
    let mut color = Vec::new();
    let mut normal = Vec::new();
    let mut orm = Vec::new();
    for j in 0..height {
        let y = ((j as f64 + 0.5) / height as f64 - 0.5) / 0.428;
        for i in 0..width {
            let x = ((i as f64 + 0.5) / width as f64 - 0.5) / 0.43;
            let phase = x * (1. + 0.045 * y.abs()) + 0.007 * (x * 19. - y * 1.7).psin();
            let line = (phase * 166. + 1.68 * (phase * 32.).psin()).psin();
            let relief = (0.32 + 0.68 * bell(y, 0., 1.11)) * (0.519 + 0.473 * noise(i / 9, j / 24));
            let pigment = 0.991 - 0.155 * line.max(0.).powi(3) * relief + 0.063 * (noise(i, j) - 0.5);
            let edge = smooth01(0.625, 1.063, y.abs().max(x.abs()));
            let dye = lerp(lip, skin, 0.082 + edge * 0.703);
            color.extend(encode(mul(dye, pigment), 1.));
            let slope = relief * line;
            normal.extend([(128. + 29. * slope) as u8, (128. + 9. * slope * x) as u8, 251, 255]);
            let wet = bell(y, 0.315, 0.52) * bell(x, 0., 0.81);
            let roughness = 0.438 + 0.063 * edge - 0.091 * wet + 0.037 * slope;
            orm.extend([255, (255. * roughness) as u8, 0, 255]);
        }
    }
    channel(&mut mat, SurfaceChannel::BaseColor, "vermilion", width, height, color);
    channel(&mut mat, SurfaceChannel::Normal, "lip creases", width, height, normal);
    channel(&mut mat, SurfaceChannel::MetallicRoughness, "moisture", width, height, orm);
    mat
}

impl Palette {
    pub fn new(spec: &HumanoidSpec, materials: &mut Vec<SurfaceMaterial>) -> Self {
        let s = &spec.skin;
        let base = reflectance(s);
        let hair = spec.hair.color;
        let lip = s.lip_tint.unwrap_or_else(|| lerp([base[0] * 0.93, base[1] * 0.446, base[2] * 0.535], hex("a44746"), 0.22));
        let size = match spec.lod { HumanoidLod::Game => 128, HumanoidLod::Medium => 256,
            HumanoidLod::High => 384, HumanoidLod::Studio => 512 };
        let mut push = |m| {
            let id = spec.material_base + materials.len() as u32;
            materials.push(m);
            id
        };
        Self {
            skin: push(skin_map(s, (size / 2).max(96), false)),
            face: push(skin_map(s, size, true)),
            nail: push(solid(lerp(base, [0.94, 0.666, 0.599], 0.35), 0.303)),
            lip: push(lip_map(lip, base, size.min(256))),
            eye: push(eye_map(&spec.eyes, size.min(256))),
            shadow: push(solid(mul(lip, 0.064), 0.912)),
            brow: push(SurfaceMaterial { double_sided: true,
                ..solid(lerp(mul(hair, 0.71), mul(base, 0.149), 0.275), 0.767) }),
            lash: push(SurfaceMaterial { double_sided: true,
                ..solid(lerp(mul(hair, 0.113), hex("1b0c0b"), 0.72), 0.67) }),
        }
    }
}
