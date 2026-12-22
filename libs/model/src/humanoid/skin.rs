//! Linear skin reflectance, facial colour zones, corneal optics and
//! deterministic pigment, pore and roughness maps. All inputs are procedural.
#![forbid(unsafe_code)]

use super::anatomy::bell;
use super::face::Head;
use super::params::{Color, EyeSpec, FacialHair, HumanoidLod, HumanoidSpec, SkinSpec};
use crate::character::hex;
use crate::character_mesh::{smooth01, Part};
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

// Constant UVs keep the sampler on a single texel at every distance.
// Leave painted surfaces, the cornea and coated lenses on their own maps.
pub(super) fn pack_swatches(base: u32, parts: &mut [Part], materials: &mut Vec<SurfaceMaterial>) {
    enum Swatch { Map(u32), Texel(usize) }
    let mut albedo = Vec::new();
    let mut orm = Vec::new();
    let mut remap = Vec::with_capacity(materials.len());
    let mut atlas = SurfaceMaterial { metallic: 1., ..SurfaceMaterial::default() };
    let mut next = base;
    materials.retain(|m| {
        let [r, g, b, _] = m.base_color;
        let plain = SurfaceMaterial { base_color: [r, g, b, 1.], roughness: m.roughness,
            metallic: m.metallic, double_sided: m.double_sided, ..SurfaceMaterial::default() };
        if *m == plain {
            remap.push(Swatch::Texel(albedo.len() / 4));
            atlas.double_sided |= m.double_sided;
            albedo.extend(encode([r, g, b], 1.));
            orm.extend([255, (255. * m.roughness).round() as u8, (255. * m.metallic).round() as u8, 255]);
            false
        } else {
            remap.push(Swatch::Map(next));
            next += 1;
            true
        }
    });
    let count = (albedo.len() / 4) as u32;
    if count == 0 { return; }
    channel(&mut atlas, SurfaceChannel::BaseColor, "detail colours", count, 1, albedo);
    channel(&mut atlas, SurfaceChannel::MetallicRoughness, "detail finish", count, 1, orm);
    materials.push(atlas);
    for part in parts {
        for p in &mut part.polys {
            match remap[(p.material - base) as usize] {
                Swatch::Map(id) => p.material = id,
                Swatch::Texel(i) => {
                    p.material = next;
                    p.uvs.resize(p.vertices.len(), [0.; 2]);
                    p.uvs.fill([(i as f64 + 0.5) / count as f64, 0.5]);
                }
            }
        }
    }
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

// Include the turn under the jaw. A bearded chin can extend below
// the horizontal section through the unshaved chin.
const FACE_SPAN: f64 = 224.;
const FACE_BOTTOM: f64 = -22.;

pub(super) fn face_uv(x: f64, y: f64, depth: f64) -> [f64; 2] {
    // Unroll the rear jaw into the bare margins of the atlas. A planar
    // projection repeats the beard on the throat as it turns away.
    let side = smooth01(32., 5., depth) * smooth01(126., 101., y) * smooth01(0., 18., x.abs());
    let lateral = x + (x.signum() * 95. - x) * side;
    [0.5 + lateral / FACE_SPAN, 1. - ((y - FACE_BOTTOM) / FACE_SPAN).clamp(0.005, 0.995)]
}

fn skin_map(spec: &HumanoidSpec, head: &Head, size: u32, facial: bool) -> SurfaceMaterial {
    let s = &spec.skin;
    let hair = &spec.hair;
    let base = reflectance(s);
    let brow_color = hair.brow_color.unwrap_or(hair.color);
    let mut mat = solid([1.; 3], 1.);
    mat.optics = GlbOptics { subsurface: s.subsurface * 0.19, subsurface_color: [1., 0.34, 0.19], ..Default::default() };
    mat.normal_scale = if facial { 0.069 + s.pores * 0.139 } else { 0.049 + s.pores * 0.097 };
    mat.occlusion_strength = 0.74;
    let pixels = (size * size) as usize;
    let mut albedo = Vec::with_capacity(4 * pixels);
    let mut normal = Vec::with_capacity(4 * pixels);
    let mut orm = Vec::with_capacity(4 * pixels);
    let dot_size = (size / 74).max(3);
    for j in 0..size {
        if j % 8 == 0 { mesh::pace(); }
        let y = FACE_BOTTOM + FACE_SPAN * (1. - (j as f64 + 0.5) / size as f64);
        let roots = facial && hair.style != "bald" && (98. ..179.).contains(&y);
        let width = if facial { head.section(y.max(0.))[0] } else { 0. };
        for i in 0..size {
            let lateral = FACE_SPAN * ((i as f64 + 0.5) / size as f64 - 0.5);
            let x = lateral.abs();
            let seed = noise(i, j);
            let pore = seed.powi(6) * (0.32 + s.pores * 0.68);
            let mottling = (noise((i + j) / 5, (size + i - j) / 5) + noise(i / 7 + 159, j / 7) - 1.) * 0.65;
            let mut oil = 0.;
            let mut blush = 0.;
            let mut pigment = 0.;
            let mut shadow = 0.;
            let mut whiskers = 0.;
            let mut brows = 0.;
            if facial {
                if (104. ..153.).contains(&y) {
                    let (arch, half) = head.brow_arc(x);
                    let grain = noise(i + j / 2, j / 4);
                    let density = smooth01(0., 1.35, half) * smooth01(half + 1.12, half * 0.32, (y - arch).abs());
                    brows = density * (0.66 + 0.28 * grain);
                }
                if hair.facial_hair != FacialHair::None {
                    let grain = noise(i + j / 3, j / 4) + 0.31 * seed;
                    let field = hair.facial_hair.coverage(head, x, y + 2.45 * (grain - 0.65));
                    let sideburn = smooth01(width + 2., width - 5.7, x);
                    whiskers = field * (0.821 + 0.204 * grain) * sideburn;
                }
                if roots && x < width {
                    // Blend the short roots into the same temple curve
                    // as the hair mesh. Keep the parting asymmetric.
                    let a = (lateral / width).pasin();
                    let edge = hair.hairline(a);
                    let height = edge + head.occipital_rise(edge, a.psin(), a.pcos());
                    let grain = noise(i + j / 3, j / 4) + 0.24 * seed;
                    let root = smooth01(-6.8, 2.4, y - height + 3.4 * (grain - 0.61));
                    whiskers = whiskers.max(root * (0.32 + 0.46 * grain));
                }
                let cheek = bell(x, 42., 33.) * bell(y, 83., 31.);
                let (nose_y, scale) = head.nose();
                let nose = if head.has_nose { bell(x / scale, 0., 19.) * bell(y, nose_y + 6., 29.) } else { 0. };
                let socket = bell(x, head.eye_center(), 25.) * bell(y, 109., 20.);
                let lid = bell(y, 98.4 + (x - head.eye_center()).powi(2) / 58., 2.35)
                    * bell(x, head.eye_center(), 12.);
                let wing = if head.has_nose { bell(x / scale, 17.74, 3.71) * bell(y, nose_y - 1.29, 6.15) } else { 0. };
                let philtrum = bell(x, 0., 4.33) * bell(y, nose_y - 14., 6.);
                let fold = bell(x, head.mouth() + 2.9 + (44. - y) * 0.42, 3.47) * bell(y, 44., 9.1);
                let brow = bell(x, 29., 39.) * bell(y, 137., 25.);
                blush = (0.157 + s.redness * 0.57) * (cheek + 0.62 * nose);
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
                shadow = 0.184 * socket + 0.124 * wrinkle + 0.106 * bell(y, 0., 12.)
                    + 0.129 * temple + (0.057 + 0.087 * s.age) * hollow
                    + (0.126 + 0.096 * s.age) * lid + 0.215 * wing + 0.076 * philtrum
                    + (0.081 + 0.119 * s.age) * fold;
            }
            let tone = (1. + (seed - 0.5) * 0.034 + mottling * 0.023 - 0.063 * pore - pigment - shadow).max(0.);
            let warmth = 1. + 0.034 * s.subsurface;
            let color = [base[0] * warmth * (1. + 0.097 * blush), base[1] * (1. - 0.27 * blush), base[2] * (1. - 0.24 * blush)];
            let fiber = mul(hair.color, 0.44 + 0.95 * noise(i + j / 3, j / 5));
            let tinted = lerp(mul(color, tone), fiber, whiskers.min(1.));
            albedo.extend(encode(lerp(tinted, brow_color, brows), 1.));
            let bump = |n: f64| (128. + (seed - n) * (16. + 9. * s.age + 36. * whiskers)).round() as u8;
            normal.extend([bump(noise((i + 1) % size, j)), bump(noise(i, (j + 1) % size)), 253, 255]);
            let roughness = (s.roughness + 0.069 * (pore - 0.14) - 0.077 * oil + 0.04 * s.age + 0.063 + 0.17 * whiskers).clamp(0.13, 1.);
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
    let pupil = 0.263 + 0.381 * e.pupil;
    for j in 0..size {
        if j % 16 == 0 { mesh::pace(); }
        let coord = |i| ((i as f64 + 0.5) / size as f64 - 0.5) * 34. / 6.26;
        let y = coord(j);
        for i in 0..size {
            let x = coord(i);
            let r = (x * x + y * y).sqrt();
            let mut color = lerp([0.212, 0.159, 0.149], [0.492, 0.474, 0.445], e.clarity);
            let corner = smooth01(1.12, 2.39, r);
            color = lerp(color, [0.322, 0.171, 0.174], corner * 0.709);
            if r < 1.058 {
                let theta = y.patan2(x);
                let phase = theta + 0.015 * (r * 11. + theta * 5.).psin();
                let angle = ((phase / TAU + 0.5).rem_euclid(1.) * 223.) as u32;
                let ray = (phase * 91. + 2. * r).psin() * 0.21 + 0.66 * (noise(angle, 130) - 0.5)
                    + 0.25 * (phase * 37. - r * 9.).psin() + 0.19 * (phase * 21. + r * 3.).psin() + 0.11 * noise(i, j);
                let collarette = bell(r, pupil + 0.112 + 0.042 * (13. * theta).psin(), 0.155);
                let limbus = (0.419 + 0.493 * e.limbal_ring) * smooth01(0.771, 0.95, r);
                let mut iris = mul(e.iris, (1.084 + 0.78 * ray + 0.44 * y).max(0.1) * (1. - limbus));
                iris = lerp(iris, [0.359, 0.157, 0.048], collarette * 0.34);
                iris = lerp([0.005, 0.004, 0.006], iris, smooth01(pupil - 0.026, pupil + 0.035, r));
                color = lerp(iris, color, smooth01(0.964, 1.046, r));
            }
            let glint = |a: f64, b: f64, width: f64| bell((x - a).phypot(y - b), 0., width);
            let occlusion = 0.314 + 0.686 * smooth01(-0.716, 0.243, y);
            color = lerp(mul(color, occlusion), [1., 0.985, 0.945],
                glint(0.302, -0.217, 0.206) + 0.371 * glint(-0.461, 0.276, 0.107));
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
            let dye = lerp(lip, skin, 0.145 + edge * 0.669);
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
    pub fn new(spec: &HumanoidSpec, head: &Head, materials: &mut Vec<SurfaceMaterial>) -> Self {
        let s = &spec.skin;
        let base = reflectance(s);
        let hair = spec.hair.color;
        let lip = s.lip_tint.unwrap_or_else(|| lerp([base[0] * 0.837, base[1] * 0.543, base[2] * 0.659], hex("954e4e"), 0.147));
        let size = match spec.lod { HumanoidLod::Game => 128, HumanoidLod::Medium => 256,
            HumanoidLod::High => 384, HumanoidLod::Studio => 512 };
        let mut push = |m| {
            let id = spec.material_base + materials.len() as u32;
            materials.push(m);
            id
        };
        Self {
            skin: push(skin_map(spec, head, (size / 2).max(96), false)),
            face: push(skin_map(spec, head, size.max(256), true)),
            nail: push(solid(lerp(base, [0.94, 0.666, 0.599], 0.35), 0.303)),
            lip: push(lip_map(lip, base, size.min(256))),
            eye: push(eye_map(&spec.eyes, size.min(256))),
            shadow: push(solid(mul(lip, 0.064), 0.912)),
            brow: push(SurfaceMaterial { double_sided: true,
                ..solid(spec.hair.brow_color.unwrap_or_else(|| lerp(mul(hair, 0.71), mul(base, 0.149), 0.275)), 0.767) }),
            lash: push(SurfaceMaterial { double_sided: true,
                ..solid(lerp(mul(hair, 0.113), hex("1b0c0b"), 0.72), 0.67) }),
        }
    }
}
