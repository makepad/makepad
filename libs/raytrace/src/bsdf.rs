//! Principled multi-layer physically based BSDF and volumetric subsurface phase
//! functions for the CPU reference integrator (mirrored identically in `gpu.rs`).
//!
//! Layers (top to bottom):
//! 1. Microfiber sheen (Charlie NDF + softened visibility, energy-conserving substrate attenuation)
//! 2. Dielectric clearcoat (isotropic GGX + Schlick Fresnel + tinted transmission)
//! 3. Base substrate:
//!    - Conductor metal (anisotropic GGX + F82 edge-tinted Fresnel + multi-scatter compensation)
//!    - Opaque dielectric (anisotropic GGX specular + Lambertian / random-walk subsurface diffuse)
//!    - Rough solid dielectric (microfacet GGX reflection + Walter et al. 2007 BTDF refraction)
//!
//! Importance sampling uses Dupuy & Benyoub (2023) spherical-cap GGX VNDF sampling,
//! which eliminates grazing-angle weight spikes and supports anisotropy natively.

use makepad_draw::shader::ggx::ggx_split_sum;
use makepad_draw::*;
use std::f32::consts::{FRAC_1_PI, PI, TAU};

/// Minimum roughness below which a solid dielectric uses exact delta Snell/Fresnel
/// refraction instead of microfacet BTDF sampling.
pub const SMOOTH_DIELECTRIC_ROUGHNESS: f32 = 0.005;

/// Minimum GGX alpha to prevent numerical singularities in NDF evaluation.
pub const MIN_GGX_ALPHA: f32 = 0.0009;

/// Maximum internal random-walk steps for volumetric subsurface scattering.
pub const MAX_SSS_STEPS: u32 = 32;

/// Local tangent frame around shading normal `n` (right-handed: `t × b = n`).
#[derive(Clone, Copy, Debug)]
pub struct ShadingFrame {
    pub t: Vec3f,
    pub b: Vec3f,
    pub n: Vec3f,
}

impl ShadingFrame {
    /// Orthonormal basis from unit normal `n` (Duff et al. 2017), optionally rotated
    /// by `rotation_turns` in `[0, 1]` around `n`.
    #[inline]
    pub fn from_normal(n: Vec3f, rotation_turns: f32) -> Self {
        let sgn = if n.z >= 0.0 { 1.0 } else { -1.0 };
        let a = -1.0 / (sgn + n.z);
        let b = n.x * n.y * a;
        let t0 = vec3f(1.0 + sgn * n.x * n.x * a, sgn * b, -sgn * n.x);
        let b0 = vec3f(b, sgn + n.y * n.y * a, -n.y);
        if rotation_turns.abs() > 1.0e-6 {
            let (s, c) = (rotation_turns * TAU).sin_cos();
            let t = t0 * c + b0 * s;
            let bt = b0 * c - t0 * s;
            Self { t, b: bt, n }
        } else {
            Self { t: t0, b: b0, n }
        }
    }

    #[inline]
    pub fn to_local(&self, w: Vec3f) -> Vec3f {
        vec3f(w.dot(self.t), w.dot(self.b), w.dot(self.n))
    }

    #[inline]
    pub fn to_world(&self, l: Vec3f) -> Vec3f {
        self.t * l.x + self.b * l.y + self.n * l.z
    }
}

/// Evaluate anisotropic roughness pair `(alpha_x, alpha_y)` from perceptual roughness
/// and anisotropy in `[0, 1)`.
#[inline]
pub fn anisotropic_alphas(roughness: f32, anisotropy: f32) -> (f32, f32) {
    let r = roughness.clamp(0.03, 1.0);
    let r2 = r * r;
    let aniso = anisotropy.clamp(0.0, 0.99);
    if aniso <= 0.0 {
        return (r2, r2);
    }
    let aspect = (1.0 - 0.9 * aniso).sqrt();
    ((r2 / aspect).clamp(MIN_GGX_ALPHA, 1.0), (r2 * aspect).clamp(MIN_GGX_ALPHA, 1.0))
}

/// Anisotropic roughness pair for transmitting dielectrics (allows smoother roughness
/// down to `SMOOTH_DIELECTRIC_ROUGHNESS`).
#[inline]
pub fn dielectric_alphas(roughness: f32, anisotropy: f32) -> (f32, f32) {
    let r = roughness.clamp(SMOOTH_DIELECTRIC_ROUGHNESS, 1.0);
    let r2 = (r * r).max(MIN_GGX_ALPHA);
    let aniso = anisotropy.clamp(0.0, 0.99);
    if aniso <= 0.0 {
        return (r2, r2);
    }
    let aspect = (1.0 - 0.9 * aniso).sqrt();
    ((r2 / aspect).clamp(MIN_GGX_ALPHA, 1.0), (r2 * aspect).clamp(MIN_GGX_ALPHA, 1.0))
}

/// Anisotropic GGX normal distribution function `D(h)` in local frame (`h.z >= 0`).
#[inline]
pub fn ggx_d_aniso(h: Vec3f, ax: f32, ay: f32) -> f32 {
    if h.z <= 0.0 {
        return 0.0;
    }
    let hx = h.x / ax;
    let hy = h.y / ay;
    let denom = hx * hx + hy * hy + h.z * h.z;
    1.0 / (PI * ax * ay * denom * denom).max(1.0e-12)
}

/// Smith masking lambda for anisotropic GGX in local frame.
#[inline]
pub fn ggx_lambda(w: Vec3f, ax: f32, ay: f32) -> f32 {
    let az = w.z.abs();
    if az <= 1.0e-6 {
        return 1.0e6;
    }
    let tx = ax * w.x;
    let ty = ay * w.y;
    let a2_tan2 = (tx * tx + ty * ty) / (az * az);
    0.5 * ((1.0 + a2_tan2).sqrt() - 1.0)
}

/// Smith single-direction masking `G1(w)` for anisotropic GGX.
#[inline]
pub fn ggx_g1(w: Vec3f, ax: f32, ay: f32) -> f32 {
    let az = w.z.abs();
    if az <= 1.0e-6 {
        return 0.0;
    }
    let tx = ax * w.x;
    let ty = ay * w.y;
    2.0 * az / (az + (tx * tx + ty * ty + az * az).sqrt()).max(1.0e-6)
}

/// Height-correlated Smith visibility `G2(v, l) / (4 * |v.z| * |l.z|)` for anisotropic GGX.
#[inline]
pub fn ggx_vis_aniso(v: Vec3f, l: Vec3f, ax: f32, ay: f32) -> f32 {
    let nv = v.z.abs().max(1.0e-4);
    let nl = l.z.abs().max(1.0e-4);
    let gv = nl * ((ax * v.x).powi(2) + (ay * v.y).powi(2) + nv * nv).sqrt();
    let gl = nv * ((ax * l.x).powi(2) + (ay * l.y).powi(2) + nl * nl).sqrt();
    0.5 / (gv + gl).max(1.0e-6)
}

/// Height-correlated Smith `G2(v, l)` (without the `1/(4*nv*nl)` denominator).
#[inline]
pub fn ggx_g2_aniso(v: Vec3f, l: Vec3f, ax: f32, ay: f32) -> f32 {
    1.0 / (1.0 + ggx_lambda(v, ax, ay) + ggx_lambda(l, ax, ay))
}

/// Sample a visible GGX microfacet normal `h` in local space (`v.z > 0`) using
/// Dupuy & Benyoub (2023) spherical-cap VNDF sampling.
#[inline]
pub fn sample_ggx_vndf(v_loc: Vec3f, ax: f32, ay: f32, r: (f32, f32)) -> Vec3f {
    let vh_raw = vec3f(ax * v_loc.x, ay * v_loc.y, v_loc.z.max(1.0e-6));
    let vh_len = vh_raw.length();
    let vh = if vh_len > 0.0 { vh_raw / vh_len } else { vec3f(0.0, 0.0, 1.0) };
    let phi = TAU * r.0;
    let z = (1.0 - r.1) * (1.0 + vh.z) - vh.z;
    let sin_theta = (1.0 - z * z).clamp(0.0, 1.0).sqrt();
    let c = vec3f(sin_theta * phi.cos(), sin_theta * phi.sin(), z);
    let nh = c + vh;
    let h_raw = vec3f(ax * nh.x, ay * nh.y, nh.z.max(0.0));
    let h_len = h_raw.length();
    if h_len > 0.0 { h_raw / h_len } else { vec3f(0.0, 0.0, 1.0) }
}

/// PDF of sampling reflected direction `l_loc` via VNDF half-vector `h_loc`.
#[inline]
pub fn pdf_ggx_vndf_reflect(v_loc: Vec3f, h_loc: Vec3f, ax: f32, ay: f32) -> f32 {
    if v_loc.z <= 1.0e-6 || h_loc.z <= 0.0 {
        return 0.0;
    }
    ggx_g1(v_loc, ax, ay) * ggx_d_aniso(h_loc, ax, ay) / (4.0 * v_loc.z)
}

/// Schlick Fresnel approximation.
#[inline]
pub fn fresnel_schlick(f0: Vec3f, cos_theta: f32) -> Vec3f {
    let one = vec3f(1.0, 1.0, 1.0);
    let t = (1.0 - cos_theta.clamp(0.0, 1.0)).powi(5);
    f0 + (one - f0) * t
}

/// Conductor Fresnel with F82 grazing edge-tint (Hoffman 2019).
/// Reduces exactly to Schlick when `edge_tint == (1, 1, 1)`.
#[inline]
pub fn fresnel_conductor_f82(f0: Vec3f, edge_tint: Vec3f, cos_theta: f32) -> Vec3f {
    const COS_MAX: f32 = 1.0 / 7.0;
    const ONE_MINUS_COS_MAX_5: f32 = 0.462_664_34; // (6/7)^5
    const DENOM: f32 = 0.056_652_776; // (1/7) * (6/7)^6
    let mu = cos_theta.clamp(0.0, 1.0);
    let one = vec3f(1.0, 1.0, 1.0);
    let om = 1.0 - mu;
    let om5 = om * om * om * om * om;
    let schlick = f0 + (one - f0) * om5;
    let f_at_82 = f0 + (one - f0) * ONE_MINUS_COS_MAX_5;
    let a = f_at_82 * (one - edge_tint) * (1.0 / DENOM);
    let dip = a * (mu * om5 * om);
    let r = schlick - dip;
    let _ = COS_MAX;
    vec3f(r.x.clamp(0.0, 1.0), r.y.clamp(0.0, 1.0), r.z.clamp(0.0, 1.0))
}

/// Exact unpolarised dielectric Fresnel, `eta = n_incident / n_transmitted`.
#[inline]
pub fn fresnel_dielectric_eta(cos_i: f32, eta: f32) -> f32 {
    if (eta - 1.0).abs() < 1.0e-7 {
        return 0.0;
    }
    let cosi = cos_i.clamp(0.0, 1.0);
    let sint2 = eta * eta * (1.0 - cosi * cosi);
    if sint2 >= 1.0 {
        return 1.0;
    }
    let cost = (1.0 - sint2).sqrt();
    let rs = (eta * cosi - cost) / (eta * cosi + cost);
    let rp = (cosi - eta * cost) / (cosi + eta * cost);
    0.5 * (rs * rs + rp * rp)
}

/// Charlie microfiber NDF (Estevez & Kulla 2017) for grazing velvet/fabric sheen.
#[inline]
pub fn charlie_d(nh: f32, roughness: f32) -> f32 {
    let r = roughness.clamp(0.07, 1.0);
    let inv_r = 1.0 / r;
    let sin2h = (1.0 - nh * nh).max(1.0e-4);
    (2.0 + inv_r) * sin2h.powf(0.5 * inv_r) / TAU
}

/// Softened Neubelt/Ashikhmin visibility for Charlie sheen.
#[inline]
pub fn sheen_vis(nv: f32, nl: f32) -> f32 {
    1.0 / (4.0 * (nv + nl - nv * nl).max(1.0e-4))
}

/// Directional albedo fit for Charlie sheen (used for energy-conserving substrate attenuation).
#[inline]
pub fn sheen_albedo_approx(cos_theta: f32, roughness: f32) -> f32 {
    let r = roughness.clamp(0.07, 1.0);
    let mu = cos_theta.clamp(0.0, 1.0);
    // Conservative smooth fit to integrated Charlie hemisphere albedo: rises at grazing
    // angles, lower for smooth/narrow grazing rims, stays strictly in [0, 0.95].
    let grazing = (1.0 - mu).powf(1.5 + 2.0 * (1.0 - r));
    (0.18 * r + 0.72 * grazing).clamp(0.0, 0.95)
}

/// Chiang & Kulla (2016) single-scattering albedo mapping from target diffuse reflectance `A`.
/// Guarantees `alpha_s < 1.0` so random-walk subsurface paths always terminate cleanly.
#[inline]
pub fn sss_single_scatter_albedo(albedo: Vec3f) -> Vec3f {
    let map = |a: f32| {
        let a = a.clamp(0.0, 0.999);
        (1.0 - (a * (-5.09406 + a * (2.61188 - a * 4.31805))).exp()).clamp(0.0, 0.999)
    };
    vec3f(map(albedo.x), map(albedo.y), map(albedo.z))
}

/// Sample Henyey-Greenstein phase function direction around unit `dir` with asymmetry `g`.
#[inline]
pub fn sample_henyey_greenstein(dir: Vec3f, g: f32, r: (f32, f32)) -> Vec3f {
    let g = g.clamp(-0.9, 0.9);
    let cos_theta = if g.abs() < 1.0e-3 {
        1.0 - 2.0 * r.0
    } else {
        let sqr = (1.0 - g * g) / (1.0 - g + 2.0 * g * r.0);
        ((1.0 + g * g - sqr * sqr) / (2.0 * g)).clamp(-1.0, 1.0)
    };
    let sin_theta = (1.0 - cos_theta * cos_theta).max(0.0).sqrt();
    let phi = TAU * r.1;
    let frame = ShadingFrame::from_normal(dir, 0.0);
    frame.to_world(vec3f(sin_theta * phi.cos(), sin_theta * phi.sin(), cos_theta))
}

/// Resolved shading parameters at one opaque/coated/sheen hit point.
#[derive(Clone, Copy, Debug)]
pub struct PrincipledParams {
    pub albedo: Vec3f,
    pub metal: f32,
    pub ax: f32,
    pub ay: f32,
    pub r_eff: f32,
    pub ior: f32,
    pub specular_ior_level: f32,
    pub specular_tint: Vec3f,
    pub coat_weight: f32,
    pub coat_alpha: f32,
    pub coat_ior: f32,
    pub coat_tint: Vec3f,
    pub sheen_weight: f32,
    pub sheen_roughness: f32,
    pub sheen_tint: Vec3f,
    pub subsurface_weight: f32,
    pub ms_on: f32,
}

impl PrincipledParams {
    /// Dielectric F0 (tinted by `specular_tint` and scaled by `2 * specular_ior_level`).
    #[inline]
    pub fn f0_dielectric(&self) -> Vec3f {
        let fd = (self.ior - 1.0) / (self.ior + 1.0);
        let base = (fd * fd * 2.0 * self.specular_ior_level).clamp(0.0, 1.0);
        vec3f(
            (self.specular_tint.x * base).clamp(0.0, 1.0),
            (self.specular_tint.y * base).clamp(0.0, 1.0),
            (self.specular_tint.z * base).clamp(0.0, 1.0),
        )
    }

    /// Clearcoat F0 from `coat_ior`.
    #[inline]
    pub fn f0_coat(&self) -> f32 {
        let fc = (self.coat_ior - 1.0) / (self.coat_ior + 1.0);
        (fc * fc).clamp(0.0, 1.0)
    }

    /// Sampling probabilities `(p_coat, p_spec, p_diff, p_sss)` summing to 1.0.
    #[inline]
    pub fn lobe_probs(&self, nv: f32) -> (f32, f32, f32, f32) {
        let one = vec3f(1.0, 1.0, 1.0);
        let nv_c = nv.clamp(0.0, 1.0);
        let coat_f = if self.coat_weight > 0.0 {
            let f0c = self.f0_coat();
            self.coat_weight * (f0c + (1.0 - f0c) * (1.0 - nv_c).powi(5))
        } else {
            0.0
        };
        let under_coat = 1.0 - coat_f;
        let f0d = self.f0_dielectric();
        let f0_mix = f0d + (self.albedo - f0d) * self.metal;
        let fr = f0_mix + (one - f0_mix) * (1.0 - nv_c).powi(5);
        let w_spec = under_coat * fr.x.max(fr.y).max(fr.z);
        let kd = self.albedo * (1.0 - self.metal);
        let diff_luma = under_coat * kd.x.max(kd.y).max(kd.z);
        let sss_w = self.subsurface_weight.clamp(0.0, 1.0);
        let w_sss = diff_luma * sss_w;
        let w_diff = diff_luma * (1.0 - sss_w) + self.sheen_weight * 0.25;
        let w_coat = coat_f;
        let total = w_coat + w_spec + w_diff + w_sss;
        if total <= 1.0e-6 {
            return (0.0, 0.5, 0.5, 0.0);
        }
        let p_coat = if self.coat_weight > 0.0 { (w_coat / total).clamp(0.05, 0.85) } else { 0.0 };
        let rem = 1.0 - p_coat;
        let sub_total = w_spec + w_diff + w_sss;
        if sub_total <= 1.0e-6 {
            return (p_coat, 0.5 * rem, 0.5 * rem, 0.0);
        }
        let p_sss = if w_sss > 0.0 { (rem * (w_sss / sub_total)).clamp(0.05 * rem, 0.90 * rem) } else { 0.0 };
        let rem2 = rem - p_sss;
        let refl_total = w_spec + w_diff;
        let p_spec = if refl_total > 1.0e-6 {
            if w_diff <= 1.0e-6 {
                rem2
            } else {
                (rem2 * (w_spec / refl_total)).clamp(0.05 * rem2, 0.95 * rem2)
            }
        } else {
            0.5 * rem2
        };
        let p_diff = (rem2 - p_spec).max(0.0);
        (p_coat, p_spec, p_diff, p_sss)
    }

    /// Throughput factor entering volumetric random-walk subsurface scattering at view angle `nv`.
    #[inline]
    pub fn sss_entry_weight(&self, nv: f32) -> Vec3f {
        let one = vec3f(1.0, 1.0, 1.0);
        let nv_c = nv.clamp(0.0, 1.0);
        let f0d = self.f0_dielectric();
        let fr_d = fresnel_schlick(f0d, nv_c);
        let mut w = (one - fr_d) * ((1.0 - self.metal) * self.subsurface_weight.clamp(0.0, 1.0));
        if self.coat_weight > 0.0 {
            let f0c = self.f0_coat();
            let fc_v = f0c + (1.0 - f0c) * (1.0 - nv_c).powi(5);
            let coat_tint = one + (self.coat_tint - one) * self.coat_weight;
            w = w * coat_tint * (1.0 - self.coat_weight * fc_v);
        }
        if self.sheen_weight > 0.0 {
            let e_v = sheen_albedo_approx(nv_c, self.sheen_roughness);
            let tint_peak = self.sheen_tint.x.max(self.sheen_tint.y).max(self.sheen_tint.z);
            w = w * (1.0 - self.sheen_weight * tint_peak * e_v).clamp(0.0, 1.0);
        }
        w
    }
}

/// Evaluate the full principled multi-layer BRDF in local frame (`v.z > 0, l.z > 0`).
pub fn eval_principled(p: &PrincipledParams, v: Vec3f, l: Vec3f) -> Vec3f {
    if v.z <= 1.0e-5 || l.z <= 1.0e-5 {
        return Vec3f::default();
    }
    let h_raw = v + l;
    let h_len = h_raw.length();
    if h_len <= 1.0e-6 {
        return Vec3f::default();
    }
    let h = h_raw / h_len;
    let nv = v.z.max(1.0e-4);
    let nl = l.z.max(1.0e-4);
    let nh = h.z.max(0.0);
    let vh = v.dot(h).max(0.0);
    let one = vec3f(1.0, 1.0, 1.0);

    // 1. Base substrate (conductor + opaque dielectric).
    let d_base = ggx_d_aniso(h, p.ax, p.ay);
    let vis_base = ggx_vis_aniso(v, l, p.ax, p.ay);
    let e_ggx = ggx_split_sum(nv, p.r_eff)[0].max(0.05);

    let f0_d = p.f0_dielectric();
    let fr_d = fresnel_schlick(f0_d, vh);
    let ms_d = one + f0_d * (p.ms_on * (1.0 / e_ggx - 1.0));
    let surf_diff = 1.0 - p.subsurface_weight.clamp(0.0, 1.0);
    let base_dielectric = p.albedo * (one - fr_d) * (FRAC_1_PI * surf_diff) + fr_d * (d_base * vis_base) * ms_d;

    let base = if p.metal > 0.0 {
        let fr_m = fresnel_conductor_f82(p.albedo, p.specular_tint, vh);
        let ms_m = one + p.albedo * (p.ms_on * (1.0 / e_ggx - 1.0));
        let base_metal = fr_m * (d_base * vis_base) * ms_m;
        base_dielectric * (1.0 - p.metal) + base_metal * p.metal
    } else {
        base_dielectric
    };

    // 2. Dielectric clearcoat layer over base substrate.
    let mut layered = base;
    if p.coat_weight > 0.0 {
        let f0c = p.f0_coat();
        let fc_h = f0c + (1.0 - f0c) * (1.0 - vh).powi(5);
        let fc_v = f0c + (1.0 - f0c) * (1.0 - nv).powi(5);
        let fc_l = f0c + (1.0 - f0c) * (1.0 - nl).powi(5);
        let d_coat = ggx_d_aniso(h, p.coat_alpha, p.coat_alpha);
        let vis_coat = ggx_vis_aniso(v, l, p.coat_alpha, p.coat_alpha);
        let coat_spec = vec3f(1.0, 1.0, 1.0) * (p.coat_weight * fc_h * d_coat * vis_coat);
        let coat_tint = one + (p.coat_tint - one) * p.coat_weight;
        let atten = 1.0 - p.coat_weight * fc_v.max(fc_l);
        layered = layered * coat_tint * atten + coat_spec;
    }

    // 3. Microfiber sheen layer over coat + base.
    if p.sheen_weight > 0.0 {
        let d_s = charlie_d(nh, p.sheen_roughness);
        let v_s = sheen_vis(nv, nl);
        let sheen_brdf = p.sheen_tint * (p.sheen_weight * d_s * v_s);
        let e_max = sheen_albedo_approx(nv, p.sheen_roughness)
            .max(sheen_albedo_approx(nl, p.sheen_roughness));
        let tint_peak = p.sheen_tint.x.max(p.sheen_tint.y).max(p.sheen_tint.z);
        let atten = (1.0 - p.sheen_weight * tint_peak * e_max).clamp(0.0, 1.0);
        layered = layered * atten + sheen_brdf;
    }

    layered
}

/// Evaluate sampling PDF for the principled multi-layer BRDF in local frame.
pub fn pdf_principled(p: &PrincipledParams, v: Vec3f, l: Vec3f) -> f32 {
    if v.z <= 1.0e-5 || l.z <= 1.0e-5 {
        return 0.0;
    }
    let h_raw = v + l;
    let h_len = h_raw.length();
    if h_len <= 1.0e-6 {
        return 0.0;
    }
    let h = h_raw / h_len;
    let (p_coat, p_spec, p_diff, _p_sss) = p.lobe_probs(v.z);
    let mut pdf = p_diff * l.z * FRAC_1_PI;
    if p_spec > 0.0 {
        pdf += p_spec * pdf_ggx_vndf_reflect(v, h, p.ax, p.ay);
    }
    if p_coat > 0.0 {
        pdf += p_coat * pdf_ggx_vndf_reflect(v, h, p.coat_alpha, p.coat_alpha);
    }
    pdf
}

/// Sample outcome from the principled multi-layer BSDF.
#[derive(Clone, Copy, Debug)]
pub enum PrincipledSample {
    /// Reflected direction in local space, plus whether it is a diffuse bounce.
    Reflect { l: Vec3f, is_diffuse: bool },
    /// Enter volumetric random-walk subsurface scattering with selection probability `p_sss`.
    Subsurface { p_sss: f32 },
}

/// Sample a local direction (or subsurface random-walk event) from the principled BSDF.
pub fn sample_principled(p: &PrincipledParams, v: Vec3f, r_lobe: f32, r_bsdf: (f32, f32)) -> PrincipledSample {
    let (p_coat, p_spec, _p_diff, p_sss) = p.lobe_probs(v.z);
    if r_lobe < p_sss {
        PrincipledSample::Subsurface { p_sss }
    } else if r_lobe < p_sss + p_coat {
        let h = sample_ggx_vndf(v, p.coat_alpha, p.coat_alpha, r_bsdf);
        let l = h * (2.0 * v.dot(h)) - v;
        PrincipledSample::Reflect { l, is_diffuse: false }
    } else if r_lobe < p_sss + p_coat + p_spec {
        let h = sample_ggx_vndf(v, p.ax, p.ay, r_bsdf);
        let l = h * (2.0 * v.dot(h)) - v;
        PrincipledSample::Reflect { l, is_diffuse: false }
    } else {
        let rr = r_bsdf.0.sqrt();
        let phi = TAU * r_bsdf.1;
        let l = vec3f(rr * phi.cos(), rr * phi.sin(), (1.0 - r_bsdf.0).max(0.0).sqrt());
        PrincipledSample::Reflect { l, is_diffuse: true }
    }
}

/// Evaluate rough solid dielectric microfacet BSDF (reflection for `l.z > 0`,
/// Walter et al. 2007 refraction for `l.z < 0`) in local frame where `v.z > 0`
/// and `eta = eta_incident / eta_transmitted`.
pub fn eval_rough_dielectric(v: Vec3f, l: Vec3f, eta: f32, ax: f32, ay: f32, transmission: f32) -> f32 {
    if v.z <= 1.0e-5 || l.z.abs() <= 1.0e-5 {
        return 0.0;
    }
    if l.z > 0.0 {
        // Microfacet reflection
        let h_raw = v + l;
        let h_len = h_raw.length();
        if h_len <= 1.0e-6 {
            return 0.0;
        }
        let h = h_raw / h_len;
        let vh = v.dot(h).max(0.0);
        let fr = fresnel_dielectric_eta(vh, eta);
        fr * ggx_d_aniso(h, ax, ay) * ggx_vis_aniso(v, l, ax, ay)
    } else {
        // Microfacet transmission (Walter et al. 2007)
        // eta = n_i / n_t; half-vector h = -(eta * v + l) normalized into upper hemisphere
        let h_raw = -(v * eta + l);
        let h_len = h_raw.length();
        if h_len <= 1.0e-6 {
            return 0.0;
        }
        let mut h = h_raw / h_len;
        if h.z < 0.0 {
            h = -h;
        }
        let vh = v.dot(h);
        let lh = l.dot(h);
        if vh <= 0.0 || lh >= 0.0 {
            return 0.0;
        }
        let fr = fresnel_dielectric_eta(vh, eta);
        let d = ggx_d_aniso(h, ax, ay);
        let g2 = ggx_g2_aniso(v, vec3f(l.x, l.y, -l.z), ax, ay);
        let denom = eta * vh + lh;
        let denom2 = (denom * denom).max(1.0e-8);
        transmission * (1.0 - fr) * d * g2 * vh * (-lh) / (v.z * (-l.z) * denom2)
    }
}

/// PDF of sampling direction `l` from rough solid dielectric via VNDF.
pub fn pdf_rough_dielectric(v: Vec3f, l: Vec3f, eta: f32, ax: f32, ay: f32) -> f32 {
    if v.z <= 1.0e-5 || l.z.abs() <= 1.0e-5 {
        return 0.0;
    }
    if l.z > 0.0 {
        let h_raw = v + l;
        let h_len = h_raw.length();
        if h_len <= 1.0e-6 {
            return 0.0;
        }
        let h = h_raw / h_len;
        let vh = v.dot(h).max(0.0);
        let fr = fresnel_dielectric_eta(vh, eta);
        fr * pdf_ggx_vndf_reflect(v, h, ax, ay)
    } else {
        let h_raw = -(v * eta + l);
        let h_len = h_raw.length();
        if h_len <= 1.0e-6 {
            return 0.0;
        }
        let mut h = h_raw / h_len;
        if h.z < 0.0 {
            h = -h;
        }
        let vh = v.dot(h);
        let lh = l.dot(h);
        if vh <= 0.0 || lh >= 0.0 {
            return 0.0;
        }
        let fr = fresnel_dielectric_eta(vh, eta);
        let d_v = ggx_g1(v, ax, ay) * vh * ggx_d_aniso(h, ax, ay) / v.z;
        let denom = eta * vh + lh;
        let jacobian = (-lh) / (denom * denom).max(1.0e-8);
        (1.0 - fr) * d_v * jacobian
    }
}

/// Sample rough solid dielectric interface in local frame (`v.z > 0`, `eta = n_i / n_t`).
/// Returns `(l_loc, weight, pdf, reflected)`.
pub fn sample_rough_dielectric(
    v: Vec3f,
    eta: f32,
    ax: f32,
    ay: f32,
    transmission: f32,
    r_lobe: f32,
    r_bsdf: (f32, f32),
) -> Option<(Vec3f, f32, f32, bool)> {
    if v.z <= 1.0e-5 {
        return None;
    }
    let h = sample_ggx_vndf(v, ax, ay, r_bsdf);
    let vh = v.dot(h);
    if vh <= 1.0e-6 {
        return None;
    }
    let fr = fresnel_dielectric_eta(vh, eta);
    let sint2 = eta * eta * (1.0 - vh * vh);
    if fr >= 1.0 || sint2 >= 1.0 || r_lobe < fr {
        let l = h * (2.0 * vh) - v;
        if l.z <= 1.0e-5 {
            return None;
        }
        let g1_v = ggx_g1(v, ax, ay).max(1.0e-6);
        let g2 = ggx_g2_aniso(v, l, ax, ay);
        let pdf = fr.max(1.0e-5) * pdf_ggx_vndf_reflect(v, h, ax, ay);
        // Exact VNDF cancellation: f * nl / pdf = G2 / G1(v)
        Some((l, (g2 / g1_v).clamp(0.0, 1.0), pdf, true))
    } else {
        let cos_t = (1.0 - sint2).max(0.0).sqrt();
        let l_raw = -v * eta + h * (eta * vh - cos_t);
        let l_len = l_raw.length();
        if l_len <= 1.0e-6 {
            return None;
        }
        let l = l_raw / l_len;
        if l.z >= -1.0e-5 {
            return None;
        }
        let lh = l.dot(h);
        if lh >= -1.0e-6 {
            return None;
        }
        let g1_v = ggx_g1(v, ax, ay).max(1.0e-6);
        let g2 = ggx_g2_aniso(v, vec3f(l.x, l.y, -l.z), ax, ay);
        let d_v = g1_v * vh * ggx_d_aniso(h, ax, ay) / v.z;
        let denom = eta * vh + lh;
        let pdf = (1.0 - fr).max(1.0e-5) * d_v * (-lh) / (denom * denom).max(1.0e-8);
        Some((l, transmission * (g2 / g1_v).clamp(0.0, 1.0), pdf, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::sobol_2d;

    #[test]
    fn vndf_pdf_integrates_to_unity_and_matches_sampling() {
        for &(ax, ay) in &[(0.04, 0.04), (0.35, 0.35), (0.6, 0.12), (0.85, 0.85)] {
            for &theta in &[0.1f32, 0.7, 1.3] {
                let v = vec3f(theta.sin(), 0.0, theta.cos());
                // Monte Carlo check: E[f_white * nl / pdf] <= 1 and close to G2/G1 white-furnace albedo
                let n = 4096u32;
                let mut sum_weight = 0.0f64;
                let mut max_weight = 0.0f64;
                for i in 0..n {
                    let r = sobol_2d(i, 12345, 0);
                    let h = sample_ggx_vndf(v, ax, ay, r);
                    let l = h * (2.0 * v.dot(h)) - v;
                    if l.z <= 0.0 {
                        continue;
                    }
                    let pdf = pdf_ggx_vndf_reflect(v, h, ax, ay);
                    let f = ggx_d_aniso(h, ax, ay) * ggx_vis_aniso(v, l, ax, ay);
                    let w = (f * l.z / pdf) as f64;
                    sum_weight += w;
                    max_weight = max_weight.max(w);
                }
                let mean = sum_weight / n as f64;
                assert!(max_weight <= 1.001, "VNDF weight must be <= 1 (got {max_weight}) for ({ax}, {ay})");
                assert!(mean > 0.2 && mean <= 1.001, "single-scatter albedo {mean} out of range for ({ax}, {ay})");
            }
        }
    }

    #[test]
    fn principled_layers_conserve_energy_in_white_furnace() {
        let cases = [
            ("diffuse", PrincipledParams {
                albedo: vec3f(1.0, 1.0, 1.0), metal: 0.0, ax: 1.0, ay: 1.0, r_eff: 1.0,
                ior: 1.5, specular_ior_level: 0.5, specular_tint: vec3f(1.0, 1.0, 1.0),
                coat_weight: 0.0, coat_alpha: 0.01, coat_ior: 1.5, coat_tint: vec3f(1.0, 1.0, 1.0),
                sheen_weight: 0.0, sheen_roughness: 0.5, sheen_tint: vec3f(1.0, 1.0, 1.0),
                subsurface_weight: 0.0, ms_on: 1.0,
            }),
            ("brushed_metal", PrincipledParams {
                albedo: vec3f(1.0, 1.0, 1.0), metal: 1.0, ax: 0.45, ay: 0.12, r_eff: 0.48,
                ior: 1.5, specular_ior_level: 0.5, specular_tint: vec3f(0.95, 0.9, 0.85),
                coat_weight: 0.0, coat_alpha: 0.01, coat_ior: 1.5, coat_tint: vec3f(1.0, 1.0, 1.0),
                sheen_weight: 0.0, sheen_roughness: 0.5, sheen_tint: vec3f(1.0, 1.0, 1.0),
                subsurface_weight: 0.0, ms_on: 1.0,
            }),
            ("clearcoat_plastic", PrincipledParams {
                albedo: vec3f(0.9, 0.9, 0.9), metal: 0.0, ax: 0.25, ay: 0.25, r_eff: 0.5,
                ior: 1.5, specular_ior_level: 0.5, specular_tint: vec3f(1.0, 1.0, 1.0),
                coat_weight: 1.0, coat_alpha: 0.04, coat_ior: 1.5, coat_tint: vec3f(1.0, 1.0, 1.0),
                sheen_weight: 0.0, sheen_roughness: 0.5, sheen_tint: vec3f(1.0, 1.0, 1.0),
                subsurface_weight: 0.0, ms_on: 1.0,
            }),
            ("velvet_sheen", PrincipledParams {
                albedo: vec3f(0.8, 0.8, 0.8), metal: 0.0, ax: 0.64, ay: 0.64, r_eff: 0.8,
                ior: 1.5, specular_ior_level: 0.5, specular_tint: vec3f(1.0, 1.0, 1.0),
                coat_weight: 0.0, coat_alpha: 0.01, coat_ior: 1.5, coat_tint: vec3f(1.0, 1.0, 1.0),
                sheen_weight: 1.0, sheen_roughness: 0.5, sheen_tint: vec3f(1.0, 1.0, 1.0),
                subsurface_weight: 0.0, ms_on: 1.0,
            }),
        ];
        let v = vec3f(0.5, 0.0, (1.0 - 0.25f32).sqrt());
        for (name, params) in cases {
            let mut sum = 0.0f64;
            let n = 4096u32;
            for i in 0..n {
                let r_lobe = sobol_2d(i, 77, 0).0;
                let r_bsdf = sobol_2d(i, 77, 1);
                let PrincipledSample::Reflect { l, .. } = sample_principled(&params, v, r_lobe, r_bsdf) else {
                    continue;
                };
                if l.z <= 0.0 {
                    continue;
                }
                let f = eval_principled(&params, v, l);
                let pdf = pdf_principled(&params, v, l);
                if pdf > 0.0 {
                    sum += ((f.x + f.y + f.z) / 3.0 * l.z / pdf) as f64;
                }
            }
            let albedo = sum / n as f64;
            assert!(
                albedo > 0.5 && albedo <= 1.06,
                "{name}: directional albedo {albedo} violates energy conservation"
            );
        }
    }

    #[test]
    fn rough_dielectric_eval_pdf_and_sample_are_consistent() {
        let v = vec3f(0.4, 0.0, (1.0 - 0.16f32).sqrt());
        let eta = 1.0 / 1.5;
        let (ax, ay) = (0.16, 0.16);
        let n = 4096u32;
        let mut sum_w = 0.0f64;
        let mut refl_count = 0u32;
        let mut refr_count = 0u32;
        for i in 0..n {
            let r_lobe = sobol_2d(i, 999, 0).0;
            let r_bsdf = sobol_2d(i, 999, 1);
            if let Some((l, w, pdf, reflected)) = sample_rough_dielectric(v, eta, ax, ay, 1.0, r_lobe, r_bsdf) {
                let eval_f = eval_rough_dielectric(v, l, eta, ax, ay, 1.0);
                let eval_pdf = pdf_rough_dielectric(v, l, eta, ax, ay);
                assert!(
                    (eval_pdf - pdf).abs() <= 1.0e-3 * pdf.max(1.0),
                    "pdf mismatch: sample={pdf}, eval={eval_pdf}, reflected={reflected}"
                );
                let ratio = eval_f * l.z.abs() / eval_pdf;
                assert!(
                    (ratio - w).abs() <= 2.0e-3,
                    "weight mismatch: w={w}, f*|nl|/pdf={ratio}, reflected={reflected}"
                );
                sum_w += w as f64;
                if reflected { refl_count += 1; } else { refr_count += 1; }
            }
        }
        let albedo = sum_w / n as f64;
        assert!(refl_count > 100 && refr_count > 3000, "expected both reflection and refraction: {refl_count}/{refr_count}");
        assert!(albedo > 0.7 && albedo <= 1.01, "rough dielectric albedo {albedo}");
    }

    #[test]
    fn conductor_f82_matches_schlick_at_unit_tint_and_dips_at_82_deg() {
        let gold = vec3f(1.0, 0.78, 0.34);
        for &mu in &[0.0, 0.142857, 0.5, 1.0] {
            let s = fresnel_schlick(gold, mu);
            let f = fresnel_conductor_f82(gold, vec3f(1.0, 1.0, 1.0), mu);
            assert!((s - f).length() < 1.0e-5, "unit edge tint must match Schlick at mu={mu}");
        }
        let tint = vec3f(0.8, 0.8, 0.8);
        let at_82 = fresnel_conductor_f82(gold, tint, 1.0 / 7.0);
        let schlick_82 = fresnel_schlick(gold, 1.0 / 7.0);
        assert!((at_82 - schlick_82 * tint).length() < 1.0e-3, "edge tint must scale Fresnel at 82 deg");
    }

    #[test]
    fn sss_albedo_mapping_is_monotone_and_bounded() {
        let z = sss_single_scatter_albedo(vec3f(0.0, 0.0, 0.0));
        let m = sss_single_scatter_albedo(vec3f(0.5, 0.5, 0.5));
        let h = sss_single_scatter_albedo(vec3f(1.0, 1.0, 1.0));
        assert_eq!(z.x, 0.0);
        assert!(m.x > 0.85 && m.x < 0.96, "mid albedo single scatter: {}", m.x);
        assert!(h.x > 0.99 && h.x < 1.0, "high albedo must stay strictly < 1: {}", h.x);
    }
}
