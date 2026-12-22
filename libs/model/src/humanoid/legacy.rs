//! Map the character vocabulary to the same fitted surface used by
//! humanoids. Only the rig contract and add-on equipment are different.
#![forbid(unsafe_code)]

use super::anatomy::{hand_frame, Form};
use super::params::*;
use crate::character::{body::{side_sign, Body}, gear, CharacterSpec, Gen, Layer, MatDef, Mats, Tex};
use crate::character_mesh::Part;
use crate::transform::{add, mul};
use crate::{Error, Result};

fn pattern(l: &Layer) -> Option<&str> {
    Some(match l.kind.as_str() {
        "glasses" if l.style == "ballistic" => return None,
        "helmet" if l.style == "cap" => "cap",
        "glasses" if l.style != "clear" => "sunglasses",
        "pants" if l.style == "shorts" => "shorts",
        "pants" if l.tex.is_none() || l.tex == Some(Tex::Denim) => "jeans",
        "pants" => "trousers",
        "shoes" => "loafers",
        "vest" => "tactical_vest",
        "suit" => "bodysuit",
        kind if GARMENT_KINDS.contains(&kind) => kind,
        _ => return None,
    })
}

fn outfit(sp: &CharacterSpec) -> Vec<GarmentSpec> {
    let mut outfit = Vec::new();
    let mut footwear = false;
    for l in &sp.outfit {
        let Some(kind) = pattern(l) else { continue };
        footwear |= matches!(kind, "boots" | "loafers" | "sneakers" | "barefoot");
        let mut g = GarmentSpec::new(kind);
        g.color = l.color;
        g.open = l.open;
        g.accent_color = l.color2;
        g.material = match l.tex {
            Some(Tex::Linen) => "linen",
            Some(Tex::PrintedLinen) => "printed_linen",
            Some(Tex::Denim) => "denim",
            Some(Tex::Leather) => "leather",
            Some(Tex::Nylon | Tex::Camo) => "nylon",
            Some(Tex::Knit) => "knit",
            Some(Tex::Fabric | Tex::Check) => "cotton",
            _ if kind == "jacket" && l.style != "leather" => "cotton",
            _ => &g.material,
        }.to_string();
        if matches!(kind, "shirt" | "tshirt" | "sweater" | "hoodie" | "jacket") {
            g.sleeve = match l.style.as_str() {
                "short" => Some(0.34), "none" => Some(0.), "three_quarter" => Some(0.74),
                "long" | "combat" => Some(0.99), _ => None,
            };
        }
        if l.style == "rolled" { g.hem = Some(0.86); }
        if kind == "shorts" && l.style == "long" { g.hem = Some(0.36); }
        if kind == "gi" && l.style == "short" { g.sleeve = Some(0.45); }
        if l.kind == "suit" {
            let mut top = g.clone();
            top.kind = "mockneck".into();
            top.sleeve = Some(if l.style == "short" { 0.45 } else { 0.99 });
            g.kind = "trousers".into();
            top.ease = -0.5;
            outfit.push(top);
        }
        outfit.push(g);
    }
    if !footwear {
        outfit.push(GarmentSpec { color: sp.secondary, ..GarmentSpec::new("sneakers") });
    }
    outfit
}

pub(super) fn design(sp: &CharacterSpec) -> HumanoidSpec {
    let fem = sp.fem;
    let build = (sp.muscle - 1.) * 235.;
    let nose = 148. * (sp.nose_size - 1.);
    let (bridge, length, breadth) = match sp.nose.as_str() {
        "straight" => (41., 19., -9.), "broad" => (-16., -5., 62.),
        "hook" | "hooked" | "long" => (65., 65., 0.), "pointy" => (52., 43., -52.), "none" => (-100., -85., -58.),
        "small" | "button" => (-25., -17., -6.), _ => (0., 0., 0.),
    };
    let cover = gear::head_cover(sp);
    let hair = if cover.hair { "bald" } else { hair_style(&sp.hair).unwrap_or("short_textured") };
    HumanoidSpec {
        name: sp.name.clone(),
        body: BodySpec {
            height: sp.height * 100., frame: 34. - 86. * fem,
            shoulders: 404. * (sp.shoulders - 1.) - 8. * fem,
            chest: 342. * (sp.chest - 1.), bust: 68. * fem - 27.,
            waist: 284. * (sp.waist - 1.) - 23. * fem,
            hips: 352. * (sp.hips - 1.) + 52. * fem - 14.,
            pelvis: 35. * fem - 12., seat: 38. * fem,
            muscle: build, upper_arms: build * 0.38, forearms: build * 0.32,
            fullness: (sp.belly - 1.) * 91., depth: (sp.belly - 1.) * 151.,
            neck_width: (sp.neck - 1.) * 211. - 15. * fem, neck_length: 15. * fem,
            ..BodySpec::default()
        },
        face: FaceSpec {
            face_width: 540. * (sp.head_width - 1.) + 22. * sp.stylize,
            jaw_width: 210. * (sp.jaw - 1.) + 21. - 52. * fem,
            chin_length: 151. * (sp.chin - 1.) - 14. * fem,
            chin_prominence: 95. * (sp.chin - 1.), cheekbones: 21. * fem,
            nose_length: nose + length, nose_width: nose + breadth, nose_bridge: nose + bridge,
            eye_size: 277. * (sp.eye_size - 1.) + 65. * sp.stylize,
            eye_spacing: 510. * (sp.eye_spacing - 1.), eye_tilt: 7. * sp.eye_tilt,
            brow_height: 0., brow_thickness: 121. * (sp.brow - 1.),
            lip_fullness: 26. * fem, mouth_width: 313. * (sp.mouth_width - 1.),
            ear_size: 315. * (sp.ear_size - 1.),
        },
        skin: SkinSpec { color: Some(sp.skin), redness: sp.blush, freckles: sp.freckles,
            lip_tint: sp.lip_color, ..SkinSpec::default() },
        hair: HairSpec { facial_hair: if cover.balaclava.is_some() { FacialHair::None }
                else { FacialHair::parse(&sp.facial_hair).unwrap_or_default() }, brow_color: sp.brow_color,
            style: hair.into(), color: sp.hair_color, tip_color: sp.hair_color2,
            volume: (0.44 * sp.hair_volume).clamp(0., 1.), ..HairSpec::default() },
        expressions: Expressions { smile: sp.smile.max(0.), frown: (-sp.smile).max(0.), ..Default::default() },
        eyes: EyeSpec { iris: sp.eye_color, ..EyeSpec::default() },
        outfit: outfit(sp), material_base: sp.material_base, warnings: sp.warnings.clone(),
        ..HumanoidSpec::default()
    }
}

// Rigid equipment is still authored about the character landmarks. Take
// their frames and dimensions from the fitted body, including head scale.
fn layout(f: &Form, sp: &CharacterSpec) -> Body {
    let p = &f.joints;
    let u = f.u;
    let h = &f.head;
    let frames = std::array::from_fn(|i| hand_frame(p[7 + 4*i], p[8 + 4*i], side_sign(i)));
    let arm = std::array::from_fn(|i| {
        let j = 6 + 4*i;
        [p[j], p[j+1], p[j+2], add(p[j+2], mul(frames[i][0], 0.52 * f.hand_len))]
    });
    let leg = std::array::from_fn(|i| {
        let j = 13 + 4*i;
        let [x, _, z] = p[j+2];
        [p[j], p[j+1], p[j+2], p[j+3], [x, 0.024 * u, z - 0.77 * f.foot_length],
            [x, 0.035 * u, z + 0.21 * f.foot_length]]
    });
    let b = f.body;
    let depth = u * f.depth();
    Body {
        u, s: sp.stylize, hh: h.k * 229., head_c: h.point(0., 114.5, 0.),
        head_r: [h.k * h.width * 78., h.k * 114.5, h.k * 98.],
        chin_y: h.chin, nb: p[3][1], sh: f.shoulder + 0.04 * u, hipj: f.hip,
        crotch: f.hip - 0.095 * u, waist_y: f.waist, chest_y: p[2][1],
        armpit: f.shoulder - 0.088 * u, sh_half: p[10][0] + 0.049 * u, neck_r: f.neck_width,
        hip_w: [f.hip_width, 0.095 * depth, 0.116 * depth],
        waist_w: [f.waist_width(), 0.095 * depth, 0.086 * depth],
        chest_w: [f.chest_width, 0.12 * depth, 0.115 * depth],
        limb: 1.17 + 0.154 * b.frame + 0.125 * b.muscle + 0.15 * b.fullness,
        hand_len: f.hand_len, palm_w: f.palm_width, joints: p.clone(),
        arm, hand_frame: frames, leg, foot_w: 0.5 * f.foot_width,
    }
}

pub(super) fn gear<'a>(sp: &'a CharacterSpec, f: &Form, parts: &mut Vec<Part>,
    base: u32) -> Result<Gen<'a>> {
    let mut g = Gen { spec: sp, b: layout(f, sp), mats: Mats::default(), parts: Vec::new(), sockets: Vec::new() };
    use super::garments::Band;
    let mut rigid = Vec::new();
    for l in sp.outfit.iter().filter(|l| pattern(l).is_none()) {
        let (band, span, rise, tex) = match l.kind.as_str() {
            "armband" => (Band::UpperArm, [0.28, 0.48], 0.005, Tex::Fabric),
            "wraps" => (Band::Forearm, [0.87, 1.02], 0.004, Tex::Fabric),
            "gloves" => (Band::Forearm, [0.90, 1.02], 0.005, Tex::Leather),
            "bracers" => (Band::Forearm, [0.35, 0.90], 0.009, Tex::Leather),
            "greaves" => (Band::Shin, [0.10, if sp.has("boots") { 0.48 } else { 0.82 }], 0.010, Tex::Leather),
            "shin_wraps" => (Band::Shin, [0.30, 0.99], 0.005, Tex::Fabric),
            _ => { rigid.push(l); continue; }
        };
        let mat = g.mats.id(MatDef::new(l.color, gear::tex_for(l, tex)));
        g.parts.push(band.wrap(&l.kind, parts, f, mat, span, rise));
    }
    gear::build(&mut g, rigid.into_iter());
    if let Some(pack) = sp.layer("backpack") {
        let fabric = g.mats.id(MatDef::new(pack.color, gear::tex_for(pack, Tex::Nylon)));
        let trim = g.mats.id(MatDef::new(pack.color2, Tex::Nylon));
        let (part, socket) = super::garments::backpack(parts, f, fabric, trim);
        g.parts.push(part);
        g.sockets.push(("back".into(), 2, socket, [0., 0., 0., 1.]));
    }
    let cover = gear::head_cover(sp);
    let hood = cover.balaclava.map(|c| g.mats.id(MatDef::new(c, Tex::Knit)));
    let glove = sp.layer("gloves").or_else(|| sp.layer("wraps")).or_else(|| sp.layer("gauntlets")).map(|l| {
        let (color, tex) = match l.kind.as_str() {
            "gauntlets" => (mul(l.color, 0.54), Tex::Leather),
            "wraps" => (l.color, gear::tex_for(l, Tex::Fabric)),
            _ => (l.color, gear::tex_for(l, Tex::Leather)),
        };
        g.mats.id(MatDef::new(color, tex))
    });
    if base.checked_add(g.mats.list.len() as u32).is_none() {
        return Err(Error::Invalid("character material ordinal overflow"));
    }
    g.mats.base = base;
    for part in &mut g.parts {
        for poly in &mut part.polys { poly.material += base; }
    }
    let body = &mut parts[0];
    if cover.face {
        // Keep the neck through the lower gasket. The opaque shield
        // encloses the face, including moving eyelids and jaw.
        body.polys.retain(|p| p.vertices.iter().any(|&v| body.positions[v as usize][1] <= f.head.chin));
    }
    if glove.is_some() || hood.is_some() {
        for poly in &mut body.polys {
            let i = poly.vertices[0] as usize;
            if let Some(id) = glove {
                if body.weights[i].iter().any(|w| matches!(w.joint, 8 | 12 | 30..=41) && w.weight > 0.25) {
                    poly.material = base + id;
                    continue;
                }
            }
            if let Some(id) = hood {
                let [x, y, z] = f.head.local(body.positions[i]);
                if y > -43. && x.abs() < 115. && (!(89. ..126.).contains(&y) || z < 40. || x.abs() > 57.) {
                    poly.material = base + id;
                }
            }
        }
    }
    parts.append(&mut g.parts);
    g.sockets.push(("head".into(), 4, add(f.joints[4], [0., g.b.hh * 0.45, 0.]), [0., 0., 0., 1.]));
    Ok(g)
}
