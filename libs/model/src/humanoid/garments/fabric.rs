//! A repeat is a physical swatch. Every piece cut from a cloth shares the
//! same thread relief, with dye and trim carried by the panel's vertex paint.
#![forbid(unsafe_code)]

use super::*;
use super::super::skin::noise;
use crate::{GlbShading, RgbaImage, SurfaceChannel, SurfaceLayer, texture::unit_byte};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Fabric { Cotton, Linen, PrintedLinen, Knit, Denim, Leather, Satin, Nylon, Wool, Rubber, Metal }

impl Fabric {
    pub fn parse(material: &str) -> Result<Self> {
        Ok(match material {
            "cotton" => Self::Cotton, "linen" => Self::Linen, "printed_linen" => Self::PrintedLinen, "knit" => Self::Knit, "denim" => Self::Denim,
            "leather" => Self::Leather, "satin" => Self::Satin, "nylon" => Self::Nylon,
            "wool" => Self::Wool,
            _ => return Err(crate::Error::Invalid("unknown garment fabric")),
        })
    }

    /// A quarter-metre print repeat covers four repeats of the weave.
    pub fn repeat(self) -> f64 {
        if self == Self::PrintedLinen { 4. } else { 1. }
    }

    /// Dye the tops of the threads. Fronds follow a curved midrib, with
    /// alternating, tapered leaflets on either side. Each motif wraps
    /// across the tile boundary in its own local frame.
    fn print(u: f64, v: f64) -> Color {
        let local = |d: f64| d - d.round();
        let mut color = [1.; 3];
        for (x, y, c, s, length) in [(0.23, 0.32, 0.6, 0.8, 0.43),
            (0.25, 0.29, -0.927, 0.375, 0.40), (0.75, 0.73, 0.53, -0.848, 0.47),
            (0.77, 0.73, -0.72, -0.694, 0.32)] {
            let (dx, dy) = (local(u - x), local(v - y));
            let t = (c * dx + s * dy) / length;
            if !(0. ..=1.).contains(&t) { continue; }
            let w = (c * dy - s * dx) / length - 0.44 * t * (1. - t);
            let across = w.abs();
            let span = 0.27 * (4. * t * (1. - t)).sqrt() * (1. - 0.59 * t);
            if across > span { continue; }
            let rib = smooth01(0.022, 0.006, across);
            let blade = 8. * (t - across * (0.42 + 0.91 * t + 0.95 * across)) + 0.18 * w.signum();
            let tip = smooth01(span, 0.61 * span, across);
            let ink = smooth01(0.44, 0.067, local(blade).abs() + 0.29 * (1. - tip));
            let leaf = lerp3([0.46, 0.63, 0.51], [0.115, 0.332, 0.317], 0.44 * tip + 0.21 * c + 0.34 * rib);
            color = lerp3(color, leaf, ink.max(rib) * 0.89);
        }
        for (x, y, scale) in [(0.23, 0.31, 0.16), (0.74, 0.75, 0.129), (0.61, 0.83, 0.078)] {
            let (dx, dy) = (local(u - x), local(v - y));
            let radius = dx.phypot(dy) / scale;
            if radius > 1. { continue; }
            let phase = dy.patan2(dx) * 5. + 2.8 * radius;
            let edge = (0.48 + 0.5 * phase.pcos()).max(0.).sqrt();
            let petal = smooth01(0.96, 0.91, radius + 0.47 * (1. - edge));
            let pigment = lerp3([0.61, 0.093, 0.14], [1., 0.51, 0.39], radius * (0.84 + 0.13 * (phase * 3.).pcos()));
            let pollen = smooth01(0.21, 0.11, radius);
            color = lerp3(color, lerp3(pigment, [0.997, 0.81, 0.26], pollen), petal);
        }
        color
    }

    fn relief(self, u: f64, v: f64, noise: f64) -> f64 {
        // Matching phases on the four edges keep the normal tileable.
        // A 62.5 mm repeat holds 22 columns of fine jersey stitches.
        let (warp, weft) = match self {
            Self::Knit => (22., 28.), Self::Linen | Self::PrintedLinen => (17., 13.),
            Self::Cotton => (16., 16.), Self::Denim => (12., 12.), _ => (8., 8.),
        };
        let (x, y) = (TAU * warp * u, TAU * weft * v);
        let (sx, cx) = x.psin_cos();
        let (sy, cy) = y.psin_cos();
        let basket = cx * cx * (0.5 + 0.5 * sx * sy) + cy * cy * (0.5 - 0.5 * sx * sy);
        match self {
            Self::Cotton => 0.65 * basket + 0.12 * noise,
            Self::Linen | Self::PrintedLinen => {
                // Uneven slubs in the long thread stand proud of the weft.
                let slub = (3. * TAU * u + 0.21 * (TAU * v).psin()).pcos().max(0.).powi(8);
                0.46 * basket + 0.21 * slub + 0.17 * noise + 0.11 * cx
            }
            Self::Knit => {
                let rib = (x + 0.18 * sy + 0.08 * noise).pcos();
                let loop_height = (0.5 - 0.5 * rib).max(0.).sqrt();
                let chevron = (y + 3.4 * loop_height).pcos();
                0.43 + 0.17 * rib + 0.18 * chevron + 0.10 * noise
            }
            Self::Denim => 0.27 + 0.25 * (x - y).pcos() + 0.35 * basket + 0.13 * noise,
            Self::Leather => {
                let crease = (x + 1.5 * cy).psin() + (y + 0.9 * sx).psin() + 0.6 * (2. * x + 3. * y).pcos();
                0.57 - 0.3 * (1. - smooth01(0., 0.32, crease.abs())) + 0.19 * noise
            }
            Self::Satin => 0.44 + 0.3 * (2. * x + 0.2 * cy).pcos() + 0.08 * cy,
            Self::Nylon => {
                // Fine twill with a heavier reinforcing yarn every 5 mm.
                let yarn = (1.5 * x + 0.12 * sy).pcos().max((1.5 * y + 0.12 * sx).pcos());
                let twill = (1.5 * (x - y) + 0.21 * (sx + sy)).pcos();
                0.32 + 0.10 * twill + 0.17 * basket + 0.13 * smooth01(0.69, 0.99, yarn) + 0.19 * noise
            }
            Self::Wool => 0.38 * basket + 0.27 * noise + 0.13 * (x + y + cx).psin() + 0.22,
            Self::Rubber => 0.32 * noise + 0.32 + 0.16 * cx * cy,
            Self::Metal => 0.5,
        }
    }

    fn surface(self, size: usize, limits: &Limits) -> Result<SurfaceMaterial> {
        let (roughness, bump, contrast, rim) = match self {
            Self::Cotton => (0.87, 0.14, 0.062, 0.05),
            Self::Linen | Self::PrintedLinen => (0.91, 0.23, 0.092, 0.057),
            Self::Knit => (0.92, 0.27, 0.126, 0.10),
            Self::Denim => (0.86, 0.21, 0.112, 0.054),
            Self::Leather => (0.48, 0.26, 0.084, 0.01),
            Self::Satin => (0.32, 0.08, 0.035, 0.10),
            Self::Nylon => (0.65, 0.14, 0.052, 0.03),
            // Pressed wool keeps a broad, matte reflection. An additive
            // rim would whiten every glancing face of a moving pleat.
            Self::Wool => (0.99, 0.27, 0.144, 0.),
            Self::Rubber => (0.82, 0.18, 0.055, 0.),
            Self::Metal => return Ok(SurfaceMaterial { roughness: 0.29, metallic: 0.82,
                double_sided: true, ..SurfaceMaterial::default() }),
        };
        let mut mat = SurfaceMaterial {
            roughness,
            double_sided: true, normal_scale: bump,
            shading: Some(GlbShading { rim, ..GlbShading::default() }),
            ..SurfaceMaterial::default()
        };
        let blank = || RgbaImage::new(size as u32, size as u32, [255; 4], limits);
        let (mut albedo, mut normal, mut orm) = (blank()?, blank()?, blank()?);
        let mut height = Vec::with_capacity(size * size);
        let n = size as f64 / self.repeat();
        for i in 0..size * size {
            if i % 1024 == 0 { mesh::pace(); }
            let (x, y) = (i % size, i / size);
            height.push(self.relief(x as f64 / n, y as f64 / n, noise(x as u32, y as u32)));
        }
        let sample = |x: usize, y: usize| height[(y % size) * size + x % size];
        for i in 0..size * size {
            if i % 1024 == 0 { mesh::pace(); }
            let (x, y) = (i % size, i / size);
            let dx = sample(x + size - 1, y) - sample(x + 1, y);
            let dy = sample(x, y + size - 1) - sample(x, y + 1);
            let depth = if self == Self::Knit { 91. } else { 42. };
            let dir = norm([dx, dy, depth / n]);
            let raised = height[i].clamp(0., 1.);
            let shade = 1. - contrast * (1. - raised);
            let ink = if self == Self::PrintedLinen {
                Self::print(x as f64 / size as f64, y as f64 / size as f64)
            } else { [1.; 3] };
            albedo.pixels[4 * i..4 * i + 3].copy_from_slice(&ink.map(|c| unit_byte(c * shade)));
            normal.pixels[4 * i..4 * i + 3].copy_from_slice(&dir.map(|d| unit_byte(d * 0.5 + 0.5)));
            let variation = if self == Self::Wool { 0.065 } else { 0.16 };
            orm.pixels[4 * i + 1] = unit_byte(1. - variation * raised);
        }
        for (channel, image) in [
            (SurfaceChannel::BaseColor, albedo),
            (SurfaceChannel::Normal, normal),
            (SurfaceChannel::MetallicRoughness, orm),
        ] {
            mat.channels.insert(channel, vec![SurfaceLayer::new("grain", image)]);
        }
        Ok(mat)
    }
}

/// Ordinals are shared within one generated model, independent of dye.
pub(super) struct Swatches<'a> {
    base: u32,
    size: usize,
    limits: &'a Limits,
    out: &'a mut Vec<SurfaceMaterial>,
    used: Vec<(Fabric, u32)>,
}
impl<'a> Swatches<'a> {
    pub fn new(spec: &HumanoidSpec, out: &'a mut Vec<SurfaceMaterial>, limits: &'a Limits) -> Self {
        let size = match spec.lod {
            HumanoidLod::Game => 64, HumanoidLod::Medium => 96,
            HumanoidLod::High => 128, HumanoidLod::Studio => 192,
        };
        Self { base: spec.material_base, size, limits, out, used: Vec::new() }
    }

    pub fn get(&mut self, fabric: Fabric) -> Result<u32> {
        if let Some((_, id)) = self.used.iter().find(|(f, _)| *f == fabric) { return Ok(*id); }
        let id = u32::try_from(self.out.len()).ok().and_then(|i| self.base.checked_add(i))
            .ok_or(crate::Error::Budget("garment material ordinal"))?;
        // Keep four or more texels across each knit loop at game LOD.
        let size = match fabric {
            Fabric::Knit => self.size.max(128),
            Fabric::PrintedLinen => self.size.max(256),
            _ => self.size,
        };
        self.out.push(fabric.surface(size, self.limits)?);
        self.used.push((fabric, id));
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn swatches_have_repeatable_relief_and_roughness() {
        let limits = Limits::default();
        for fabric in [Fabric::Cotton, Fabric::Linen, Fabric::PrintedLinen, Fabric::Knit, Fabric::Wool, Fabric::Denim,
            Fabric::Leather, Fabric::Satin, Fabric::Nylon, Fabric::Rubber] {
            let mat = fabric.surface(64, &limits).unwrap();
            assert_eq!(mat, fabric.surface(64, &limits).unwrap());
            for channel in [SurfaceChannel::BaseColor, SurfaceChannel::Normal, SurfaceChannel::MetallicRoughness] {
                let img = &mat.channels[&channel][0].image;
                assert!(img.pixels.chunks_exact(4).any(|p| p[1] != img.pixels[1]));
                assert!(img.pixels.chunks_exact(4).all(|p| p[3] == 255));
            }
        }
    }
}
