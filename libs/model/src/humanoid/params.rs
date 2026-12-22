// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0)
// The Makepad extensions and the shared JSON/Splash reader are original Rust.
#![forbid(unsafe_code)]

use crate::character::{hex, SpecTree};
use crate::{canon::Writer, json};

pub type Color = [f64; 3];

/// The editor exposes 29 body parameters. The final five controls are
/// Makepad extensions, kept at zero for imported projects.
macro_rules! body_controls {
    ($($field:ident),*) => {
        #[derive(Clone, Copy, Debug, PartialEq)]
        pub struct BodySpec {
            /// Centimetres, including the head and excluding the hair.
            pub height: f64,
            $(pub $field: f64,)*
        }
        impl Default for BodySpec {
            fn default() -> Self { Self { height: 173., $($field: 0.,)* } }
        }
        impl BodySpec {
            pub const CONTROLS: [&'static str; 34] = ["height", $(stringify!($field),)*];
            pub fn get(&self, key: &str) -> Option<f64> {
                match key { "height" => Some(self.height), $(stringify!($field) => Some(self.$field),)* _ => None }
            }
            pub fn set(&mut self, key: &str, value: f64) -> bool {
                match key {
                    "height" => self.height = finite(value, 173.).clamp(145., 210.),
                    $(stringify!($field) => self.$field = slider(value),)*
                    _ => return false,
                }
                true
            }
            pub fn normalized(&self) -> Self {
                Self { height: finite(self.height, 173.).clamp(145., 210.), $($field: slider(self.$field) * 0.01,)* }
            }
        }
    };
}

body_controls!(
    frame, fullness, muscle, shoulders, chest, bust, waist, hips, seat, depth, torso_length,
    leg_length, thigh_length, thighs, knees, calves, ankles, foot_length, foot_width, arch,
    arm_length, upper_arms, forearms, wrists, hand_size, neck_length, neck_width, head_size,
    ribcage, pelvis, deltoids, forefoot, head_length
);

fn finite(x: f64, default: f64) -> f64 { if x.is_finite() { x } else { default } }
fn slider(x: f64) -> f64 { finite(x, 0.).clamp(-100., 100.) }

macro_rules! face_controls {
    ($($field:ident),*) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq)]
        pub struct FaceSpec { $(pub $field: f64,)* }
        impl FaceSpec {
            pub const CONTROLS: [&'static str; 16] = [$(stringify!($field),)*];
            pub fn get(&self, key: &str) -> Option<f64> {
                match key { $(stringify!($field) => Some(self.$field),)* _ => None }
            }
            pub fn set(&mut self, key: &str, value: f64) -> bool {
                match key { $(stringify!($field) => self.$field = slider(value),)* _ => return false }
                true
            }
            pub fn normalized(&self) -> Self { Self { $($field: slider(self.$field) * 0.01,)* } }
        }
    };
}
face_controls!(face_width, jaw_width, chin_length, chin_prominence, cheekbones,
    nose_length, nose_width, nose_bridge, eye_size, eye_spacing, eye_tilt, brow_height,
    brow_thickness, lip_fullness, mouth_width, ear_size);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Expressions {
    pub smile: f64, pub frown: f64, pub surprise: f64,
    pub blink_l: f64, pub blink_r: f64, pub brow_furrow: f64, pub jaw_open: f64,
}
impl Expressions {
    pub const NAMES: [&'static str; 7] = ["smile", "frown", "surprise", "blink_l", "blink_r", "brow_furrow", "jaw_open"];
    pub fn weights(&self) -> [f64; 7] {
        [self.smile, self.frown, self.surprise, self.blink_l, self.blink_r, self.brow_furrow, self.jaw_open]
            .map(|w| finite(w, 0.).clamp(0., 1.))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pose { A, T, Relaxed, Contrapposto, Stride, Squat, Reach, #[default] Neutral, Rest }
impl Pose {
    pub const STANCES: [Self; 7] = [Self::A, Self::T, Self::Relaxed, Self::Contrapposto, Self::Stride, Self::Squat, Self::Reach];
    pub fn name(self) -> &'static str {
        match self {
            Self::A => "a", Self::T => "t", Self::Relaxed => "relaxed", Self::Contrapposto => "contrapposto",
            Self::Stride => "stride", Self::Squat => "squat", Self::Reach => "reach",
            Self::Neutral => "neutral", Self::Rest => "rest",
        }
    }
    pub fn parse(name: &str) -> Option<Self> {
        Self::STANCES.into_iter().chain([Self::Neutral, Self::Rest]).find(|pose| pose.name() == name)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HumanoidLod { #[default] Game, Medium, High, Studio }

#[derive(Clone, Debug)]
pub struct SkinSpec {
    pub melanin: f64, pub warmth: f64, pub redness: f64, pub freckles: f64, pub age: f64,
    pub pores: f64, pub lip_tint: Option<Color>, pub roughness: f64, pub subsurface: f64, pub color: Option<Color>,
}
impl Default for SkinSpec {
    fn default() -> Self {
        Self { melanin: 0.32, warmth: 0.1, redness: 0.36, freckles: 0.08, age: 0.23,
            pores: 0.43, lip_tint: None, roughness: 0.51, subsurface: 0.52, color: None }
    }
}

#[derive(Clone, Debug)]
pub struct EyeSpec { pub iris: Color, pub limbal_ring: f64, pub pupil: f64, pub clarity: f64 }
impl Default for EyeSpec {
    fn default() -> Self { Self { iris: hex("826840"), limbal_ring: 0.8, pupil: 0.43, clarity: 0.8 } }
}

pub const HAIR_STYLES: [&str; 15] = ["bob", "layered_waves", "long_straight", "ponytail", "curly",
    "short_textured", "undercut", "buzz", "braids", "updo", "bald", "swept", "afro", "spiky", "mohawk"];

pub(super) fn hair_style(name: &str) -> Option<&str> {
    Some(match name {
        "waves" => "layered_waves", "short" => "short_textured", "quiff" => "swept",
        "bun" => "updo", "none" => "bald", "long" => "long_straight",
        name if HAIR_STYLES.contains(&name) => name,
        _ => return None,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum FacialHair { #[default] None, Stubble, Mustache, Goatee, Beard }

impl FacialHair {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "none" => Self::None, "stubble" => Self::Stubble, "mustache" | "moustache" => Self::Mustache,
            "goatee" => Self::Goatee, "beard" | "full" => Self::Beard, _ => return None,
        })
    }
}

#[derive(Clone, Debug)]
pub struct HairSpec {
    pub facial_hair: FacialHair, pub brow_color: Option<Color>,
    pub style: String, pub color: Color, pub tip_color: Option<Color>, pub streak_color: Option<Color>,
    pub streak_amount: f64, pub length: f64, pub volume: f64, pub wave: f64, pub part: f64, pub bangs: f64,
}
impl Default for HairSpec {
    fn default() -> Self {
        Self { facial_hair: FacialHair::None, brow_color: None, style: "short_textured".into(), color: hex("39251e"), tip_color: None, streak_color: None,
            streak_amount: 0., length: 0.5, volume: 0.45, wave: 0.35, part: -0.22, bangs: 0. }
    }
}

pub const GARMENT_KINDS: [&str; 32] = ["tshirt", "mockneck", "sweater", "foldover_sweater", "hoodie", "shirt",
    "jacket", "blazer", "tank", "bodysuit", "tactical_vest", "jeans", "trousers", "cargo", "shorts",
    "pleated_skirt", "pencil_skirt", "leggings", "sneakers", "boots", "heels", "loafers", "barefoot",
    "belt", "overalls", "gi", "armor", "cap", "beanie", "headband", "glasses", "sunglasses"];
pub const FABRICS: [&str; 9] = ["cotton", "linen", "printed_linen", "knit", "denim", "leather", "satin", "nylon", "wool"];

#[derive(Clone, Debug)]
pub struct GarmentSpec {
    pub kind: String, pub color: Color, pub accent_color: Color, pub material: String,
    /// -1 fitted, 0 designed fit, +1 oversized.
    pub ease: f64,
    /// Separate front panels on shirts, jackets and blazers.
    pub open: bool, pub sleeve: Option<f64>, pub hem: Option<f64>, pub pleats: Option<u32>,
}
impl GarmentSpec {
    pub fn new(kind: &str) -> Self {
        let (fabric, dye, trim) = match kind {
            "glasses" | "sunglasses" => ("nylon", "3d2c21", "263038"),
            "cap" | "headband" => ("cotton", "215557", "d8ccab"),
            "beanie" | "sweater" | "foldover_sweater" => ("knit", "d59c76", "ad624c"),
            "jeans" | "overalls" => ("denim", "334767", "c08c57"),
            "gi" => ("cotton", "f2efe6", "252325"),
            "shirt" | "tank" => ("cotton", "f4e9d8", "a7a4a1"),
            "trousers" | "blazer" | "pleated_skirt" => ("wool", "283747", "967853"),
            "belt" | "jacket" | "boots" | "heels" | "loafers" => ("leather", "47322a", "bd9270"),
            "sneakers" => ("leather", "eee8de", "49605f"),
            "leggings" | "bodysuit" | "mockneck" | "tactical_vest" | "armor" | "cargo" => ("nylon", "3e4947", "a2ac94"),
            "shorts" | "pencil_skirt" => ("cotton", "4b4851", "baa983"),
            _ => ("cotton", "407373", "e7d8b8"),
        };
        Self { kind: kind.into(), color: hex(dye), accent_color: hex(trim), material: fabric.into(),
            ease: 0., open: false, sleeve: None, hem: None, pleats: None }
    }
}
impl Default for GarmentSpec { fn default() -> Self { Self::new("tshirt") } }

#[derive(Clone, Debug)]
pub struct HumanoidSpec {
    pub name: String, pub body: BodySpec, pub face: FaceSpec, pub expressions: Expressions,
    pub skin: SkinSpec, pub eyes: EyeSpec, pub hair: HairSpec, pub outfit: Vec<GarmentSpec>,
    pub pose: Pose, pub animated: bool, pub fighter: bool, pub lod: HumanoidLod,
    /// Optional standalone file for a Rust caller. Projects cannot choose paths.
    pub mhr_path: Option<String>,
    /// The host installation, when supplied, takes priority over a standalone file.
    pub mhr_archive: Option<super::mhr::LocalArchive>,
    pub material_base: u32, pub warnings: Vec<String>,
}
impl Default for HumanoidSpec {
    fn default() -> Self {
        Self { name: "humanoid".into(), body: BodySpec::default(), face: FaceSpec::default(),
            expressions: Expressions::default(), skin: SkinSpec::default(), eyes: EyeSpec::default(),
            hair: HairSpec::default(), outfit: ["tshirt", "jeans", "sneakers"].map(GarmentSpec::new).into(),
            pose: Pose::Neutral, animated: true, fighter: false, lod: HumanoidLod::Game,
            mhr_path: None, mhr_archive: None, material_base: 1, warnings: Vec::new() }
    }
}

fn number<T: SpecTree>(v: &T, key: &str) -> Option<f64> {
    v.get(key)?.num().filter(|n| n.is_finite())
}
fn unit<T: SpecTree>(v: &T, key: &str, default: f64) -> f64 {
    number(v, key).unwrap_or(default).clamp(0., 1.)
}
fn color<T: SpecTree>(v: &T) -> Option<Color> {
    v.color().filter(|c| c.iter().all(|n| n.is_finite())).map(|c| c.map(|x| x.clamp(0., 1.)))
}
fn swatch<T: SpecTree>(v: &T, key: &str) -> Option<Color> { color(&v.get(key)?) }

impl HumanoidSpec {
    pub fn defaults() -> Self { Self::default() }
    pub fn has_mhr(&self) -> bool { self.mhr_archive.is_some() || self.mhr_path.is_some() }

    /// Presets are applied in inheritance order, so a flat setting on the
    /// instance overrides a nested setting on the preset (and vice versa).
    pub fn read<T: SpecTree>(v: &T, presets: &dyn Fn(&str) -> Option<T>) -> Result<Self, String> {
        let layers = crate::character::preset_layers("humanoid", v, presets)?;
        let mut s = Self::default();
        for layer in layers.iter().rev() { s.apply(layer)?; }
        Ok(s)
    }

    fn apply<T: SpecTree>(&mut self, v: &T) -> Result<(), String> {
        if let Some(name) = v.get("name").and_then(|n| n.text()) { self.name = name; }
        for section in [Some(v.clone()), v.get("body"), v.get("face"), v.get("expressions")].into_iter().flatten() {
            for key in BodySpec::CONTROLS {
                if let Some(n) = number(&section, key) { self.body.set(key, n); }
            }
            for key in FaceSpec::CONTROLS {
                if let Some(n) = number(&section, key) { self.face.set(key, n); }
            }
            let e = &mut self.expressions;
            if let Some(n) = number(&section, "blink") { e.blink_l = n.clamp(0., 1.); e.blink_r = e.blink_l; }
            e.smile = unit(&section, "smile", e.smile);
            e.frown = unit(&section, "frown", e.frown);
            e.surprise = unit(&section, "surprise", e.surprise);
            e.blink_l = unit(&section, "blink_l", e.blink_l);
            e.blink_r = unit(&section, "blink_r", e.blink_r);
            e.brow_furrow = unit(&section, "brow_furrow", e.brow_furrow);
            e.jaw_open = unit(&section, "jaw_open", e.jaw_open);
        }
        if let Some(p) = v.get("pose").and_then(|p| p.text()) {
            self.pose = Pose::parse(&p).ok_or_else(|| format!("unknown humanoid pose '{p}'"))?;
        }
        if let Some(lod) = v.get("lod").and_then(|v| v.text()) {
            self.lod = match lod.to_ascii_lowercase().as_str() {
                "game" => HumanoidLod::Game, "medium" => HumanoidLod::Medium,
                "high" => HumanoidLod::High, "studio" => HumanoidLod::Studio,
                _ => return Err(format!("unknown humanoid lod '{lod}'")),
            };
        }
        if let Some(base) = number(v, "material_base") { self.material_base = base.clamp(1., u32::MAX as f64) as u32; }
        if let Some(b) = v.get("fighter").and_then(|v| v.boolean()) { self.fighter = b; }
        if let Some(b) = v.get("animated").and_then(|v| v.boolean()) { self.animated = b; }
        if let Some(skin) = v.get("skin") {
            let s = &mut self.skin;
            s.melanin = unit(&skin, "melanin", s.melanin);
            s.warmth = number(&skin, "warmth").or_else(|| number(&skin, "undertone")).unwrap_or(s.warmth).clamp(-1., 1.);
            s.redness = unit(&skin, "redness", unit(&skin, "blush", s.redness));
            s.freckles = unit(&skin, "freckles", s.freckles);
            s.age = unit(&skin, "age", s.age);
            s.pores = unit(&skin, "pores", s.pores);
            s.roughness = unit(&skin, "roughness", s.roughness);
            s.subsurface = unit(&skin, "subsurface", unit(&skin, "subsurface_warmth", s.subsurface));
            s.lip_tint = swatch(&skin, "lip_tint").or(s.lip_tint);
            s.color = color(&skin).or_else(|| swatch(&skin, "color")).or_else(|| swatch(&skin, "base_color")).or(s.color);
        }
        if let Some(eyes) = v.get("eyes") {
            let e = &mut self.eyes;
            if let Some(iris) = eyes.get("iris").or_else(|| eyes.get("color")).or_else(|| eyes.keys().is_none().then(|| eyes.clone())) {
                e.iris = if let Some(c) = color(&iris) { c } else {
                    hex(match iris.text().as_deref().unwrap_or("") {
                        "blue_grey" => "617d93", "hazel" => "847040", "amber" => "ad6226",
                        "emerald" => "38634e", "brown" => "68412e", "dark" => "39251c", "violet" => "69548e",
                        bad => return Err(format!("unknown iris colour '{bad}'")),
                    })
                };
            }
            e.limbal_ring = unit(&eyes, "limbal_ring", e.limbal_ring);
            e.pupil = unit(&eyes, "pupil", unit(&eyes, "pupil_dilation", e.pupil));
            e.clarity = unit(&eyes, "clarity", unit(&eyes, "sclera_clarity", e.clarity));
        }
        if let Some(hair) = v.get("hair") {
            let h = &mut self.hair;
            if let Some(style) = hair.text().or_else(|| hair.get("style").and_then(|v| v.text())) {
                h.style = hair_style(&style).ok_or_else(|| format!("unknown hairstyle '{style}'"))?.into();
            }
            h.brow_color = swatch(&hair, "brow_color").or(h.brow_color);
            h.color = swatch(&hair, "color").unwrap_or(h.color);
            h.tip_color = swatch(&hair, "tip_color").or(h.tip_color);
            h.streak_color = swatch(&hair, "streak_color").or(h.streak_color);
            h.streak_amount = unit(&hair, "streak_amount", h.streak_amount);
            h.length = unit(&hair, "length", h.length);
            h.volume = unit(&hair, "volume", h.volume);
            h.wave = unit(&hair, "wave", h.wave);
            h.part = number(&hair, "part").unwrap_or(h.part).clamp(-1., 1.);
            h.bangs = unit(&hair, "bangs", h.bangs);
        }
        if let Some(cut) = v.get("facial_hair").or_else(|| v.get("hair")?.get("facial_hair")).and_then(|v| v.text()) {
            self.hair.facial_hair = FacialHair::parse(&cut).ok_or_else(|| format!("unknown facial hair '{cut}'"))?;
        }
        if let Some(outfit) = v.get("outfit") {
            let layers = outfit.items().ok_or("humanoid outfit needs a list")?;
            self.outfit.clear();
            for (index, item) in layers.into_iter().enumerate() {
                let kind = item.text().or_else(|| item.get("kind").or_else(|| item.get("type")).and_then(|k| k.text()))
                    .ok_or_else(|| format!("humanoid outfit[{index}] needs a kind"))?;
                if !GARMENT_KINDS.contains(&kind.as_str()) { return Err(format!("unknown garment '{kind}'")); }
                let mut g = GarmentSpec::new(&kind);
                if let Some(fabric) = item.get("material").and_then(|v| v.text()) {
                    if !FABRICS.contains(&fabric.as_str()) { return Err(format!("unknown fabric '{fabric}'")); }
                    g.material = fabric;
                }
                g.color = swatch(&item, "color").unwrap_or(g.color);
                g.accent_color = swatch(&item, "accent_color").unwrap_or(g.accent_color);
                g.ease = number(&item, "ease").or_else(|| number(&item, "fit")).unwrap_or(0.).clamp(-1., 1.);
                g.open = item.get("open").and_then(|v| v.boolean()).unwrap_or(false);
                g.sleeve = number(&item, "sleeve").map(|v| v.clamp(0., 1.));
                g.hem = number(&item, "hem").map(|v| v.clamp(0., 1.));
                g.pleats = number(&item, "pleats").map(|v| v.round().max(0.) as u32);
                self.outfit.push(g);
            }
        }
        for k in v.keys().unwrap_or_default() {
            if !["name", "op", "preset", "body", "face", "expressions", "skin", "eyes", "hair", "facial_hair", "outfit",
                "pose", "animated", "lod", "fighter", "material_base", "blink", "generator"].contains(&k.as_str())
                && !BodySpec::CONTROLS.contains(&k.as_str()) && !FaceSpec::CONTROLS.contains(&k.as_str())
                && !Expressions::NAMES.contains(&k.as_str()) {
                self.warnings.push(format!("humanoid: unknown key '{k}'"));
            }
        }
        Ok(())
    }

    pub(crate) fn write(&self, w: &mut Writer) -> crate::Result<()> {
        let Self { name, body, face, expressions, skin, eyes, hair, outfit, pose, animated, fighter,
            lod, mhr_path, mhr_archive, material_base, warnings: _ } = self;
        w.u64(super::HUMANOID_GENERATOR_VERSION as u64)?;
        w.string(name)?;
        for k in BodySpec::CONTROLS { w.f64(body.get(k).unwrap())?; }
        for k in FaceSpec::CONTROLS { w.f64(face.get(k).unwrap())?; }
        for n in expressions.weights() { w.f64(n)?; }
        let SkinSpec { melanin, warmth, redness, freckles, age, pores, lip_tint, roughness, subsurface, color } = skin;
        let EyeSpec { iris, limbal_ring, pupil, clarity } = eyes;
        let HairSpec { facial_hair, brow_color, style, color: root, tip_color, streak_color, streak_amount, length, volume, wave, part, bangs } = hair;
        for n in [melanin, warmth, redness, freckles, age, pores, roughness, subsurface, limbal_ring, pupil, clarity,
            streak_amount, length, volume, wave, part, bangs] { w.f64(*n)?; }
        w.string(style)?;
        w.u8(*facial_hair as u8)?;
        for c in [*lip_tint, *color, Some(*iris), Some(*root), *tip_color, *streak_color, *brow_color] {
            w.u8(c.is_some() as u8)?;
            if let Some(rgb) = c { for n in rgb { w.f64(n)?; } }
        }
        w.count(outfit.len())?;
        for GarmentSpec { kind, color, accent_color, material, ease, open, sleeve, hem, pleats } in outfit {
            w.string(kind)?;
            w.string(material)?;
            w.u8(*open as u8)?;
            for n in color.iter().chain(accent_color).chain([ease]) { w.f64(*n)?; }
            for v in [*sleeve, *hem, pleats.map(f64::from)] {
                w.u8(v.is_some() as u8)?;
                if let Some(n) = v { w.f64(n)?; }
            }
        }
        w.string(pose.name())?;
        w.u8(*animated as u8)?;
        w.u8(*fighter as u8)?;
        w.u8(*lod as u8)?;
        w.u32(*material_base)?;
        w.u8(self.has_mhr() as u8)?;
        if let Some(source) = mhr_archive {
            let (bytes, modified) = source.revision();
            w.u8(1)?;
            w.u64(bytes)?;
            w.u64(modified)?;
        } else if let Some(path) = mhr_path {
            // Standalone paths remain private to the authoring machine.
            w.u8(0)?;
            w.raw(&makepad_core_util::sha256::sha256(path.as_bytes()))?;
        }
        Ok(())
    }
}

#[path = "project.rs"]
mod project;
