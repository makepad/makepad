//! Standard glTF PBR material and per-primitive attribute augmentation.
use crate::{
    augment::{number, object, string, validation, GlbRewrite},
    GltfError, JsonValue,
};
use std::collections::HashMap;
#[derive(Clone, Debug, Default)]
pub struct GlbPbrTexture {
    pub png: Vec<u8>,
    pub mip_pngs: Vec<Vec<u8>>,
}
#[derive(Clone, Debug)]
pub struct GlbPbrMaterial {
    /// Short fur rendered from repeated surface shells; no strand geometry.
    pub fur: Option<GlbFurMaterial>,
    /// Foliage wind and clear-coat paint (`extras.makepadShading`).
    pub shading: Option<GlbShading>,
    pub base_color: [f64; 4],
    pub metallic: f64,
    pub roughness: f64,
    pub normal_scale: f64,
    pub occlusion_strength: f64,
    pub emissive: [f64; 3],
    pub emissive_strength: f64,
    pub alpha_mode: String,
    pub alpha_cutoff: f64,
    pub double_sided: bool,
    pub base_color_texture: Option<GlbPbrTexture>,
    pub metallic_roughness_texture: Option<GlbPbrTexture>,
    pub normal_texture: Option<GlbPbrTexture>,
    pub occlusion_texture: Option<GlbPbrTexture>,
    pub emissive_texture: Option<GlbPbrTexture>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlbFurMaterial {
    pub length: f64,
    pub density: f64,
    /// Procedural strand cells per model metre.
    pub scale: f64,
    pub seed: u32,
}

impl GlbFurMaterial {
    pub fn valid(self) -> bool {
        self.length.is_finite() && (0.001..=0.05).contains(&self.length)
            && self.density.is_finite() && (0.05..=1.0).contains(&self.density)
            && self.scale.is_finite() && (20.0..=1000.0).contains(&self.scale)
            && self.seed <= 65535
    }
}
/// Makepad shading terms a stock glTF material has no field for, all 0..1:
/// `wind` sways the vertices with the breeze (more toward the model's top),
/// `clearcoat` lays a mirror-smooth lacquer over the base lobe (race paint)
/// and `flake` sparkles metallic flakes under it. `impostor` (metres, 0 =
/// none) marks the layer as the model's far stand-in: drawn from that
/// distance on, when the model's other layers stop. `rim` is a soft
/// Fresnel rim of sky and back-lit sun at the silhouette: glossy toy
/// plastic with a clear coat, velvet or felt on a rough fabric.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GlbShading {
    pub wind: f64,
    pub clearcoat: f64,
    pub flake: f64,
    pub impostor: f64,
    pub rim: f64,
    /// 1 = crown normals that the foliage lane must not flip toward the viewer.
    pub crown: f64,
    /// 1 = a number plate with three blank cells and a digit strip: its digit
    /// cells show each copy's own number (the instance's plate number).
    pub plate: f64,
    /// 1 = RGB MSDF text and an independent badge SDF in alpha.
    pub msdf: f64,
    /// Linear RGBA badge fill and border; base_color is the ink.
    pub msdf_fill: [f64; 4],
    pub msdf_border: [f64; 4],
    /// Border thickness and full encoded distance range, both in texels.
    pub msdf_border_width: f64,
    pub msdf_range: f64,
    /// First blank U, cell width U, first strip U, strip cell width U.
    pub msdf_plate_cells: Option<[f64; 4]>,
    /// A vehicle's signal lamp: the layer's emission follows the copy's
    /// brake and reverse state instead of shining all the time.
    pub lamp: Option<GlbLamp>,
}

/// The role of a vehicle lamp lens (`makepadShading.lamp`). The material's
/// emission is the lamp fully lit; each copy lights it from its own
/// vehicle's signals, so one model serves a braking car and a cruising one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlbLamp {
    /// Tail lamp: dim with the lights on after dark, full while braking
    /// (a combined tail and brake lamp, as most cars have).
    Tail,
    /// Brake lamp only: dark until the brake is applied (a centre high
    /// mount or a rain light).
    Brake,
    /// Reversing lamp: lit while the vehicle is in reverse.
    Reverse,
}

impl GlbLamp {
    pub fn name(self) -> &'static str {
        match self {
            GlbLamp::Tail => "tail",
            GlbLamp::Brake => "brake",
            GlbLamp::Reverse => "reverse",
        }
    }
    pub fn from_name(name: &str) -> Option<GlbLamp> {
        match name {
            "tail" => Some(GlbLamp::Tail),
            "brake" => Some(GlbLamp::Brake),
            "reverse" => Some(GlbLamp::Reverse),
            _ => None,
        }
    }
}

impl GlbShading {
    pub fn valid(self) -> bool {
        [self.wind, self.clearcoat, self.flake, self.rim, self.plate].iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v))
            && self.impostor.is_finite() && (0.0..=100_000.0).contains(&self.impostor)
            && (self.crown == 0.0 || self.crown == 1.0)
            && (self.msdf == 0.0 || self.msdf == 1.0)
            && self.msdf_fill.iter().chain(&self.msdf_border).all(|v| v.is_finite() && (0.0..=1.0).contains(v))
            && self.msdf_border_width.is_finite() && self.msdf_border_width >= 0.0
            && self.msdf_range.is_finite() && self.msdf_range >= 0.0
            && (self.msdf == 0.0 || self.msdf_range > 0.0)
            && self.msdf_plate_cells.is_none_or(|c| self.msdf == 1.0 && self.plate > 0.0
                && c.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v))
                && c[1] > 0.0 && c[3] > 0.0 && c[0] + 3.0 * c[1] <= 1.00001 && c[2] + 10.0 * c[3] <= 1.00001)
    }
}
/// Glass, subsurface and coat terms of one material, beside its
/// [`GlbPbrMaterial`]. Each is written as its standard Khronos extension, and
/// only when it differs from the default. `clearcoat_roughness` has no
/// meaning without [`GlbShading::clearcoat`] and travels with it in
/// `extras.makepadShading`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlbOptics {
    /// `KHR_materials_transmission`: 0..1 (not alpha blending).
    pub transmission: f64,
    /// `KHR_materials_ior`: 1..2.5.
    pub ior: f64,
    /// `KHR_materials_volume`: thickness in mesh units, 0 = thin sheet.
    pub thickness: f64,
    /// Linear RGB light keeps after `attenuation_distance` inside the volume.
    pub attenuation_color: [f64; 3],
    pub attenuation_distance: f64,
    /// `KHR_materials_diffuse_transmission`: 0..1 (backlit leaves, wax).
    pub subsurface: f64,
    pub subsurface_color: [f64; 3],
    /// 0..1 roughness of the clear coat.
    pub clearcoat_roughness: f64,
}

impl Default for GlbOptics {
    fn default() -> Self {
        Self {
            transmission: 0.0,
            ior: 1.5,
            thickness: 0.0,
            attenuation_color: [1.0; 3],
            attenuation_distance: 1.0,
            subsurface: 0.0,
            subsurface_color: [1.0; 3],
            clearcoat_roughness: 0.08,
        }
    }
}

impl GlbOptics {
    pub fn valid(self) -> bool {
        self.problem().is_none()
    }
    /// The first field out of range and its range, for authors.
    pub fn problem(self) -> Option<&'static str> {
        let unit = |v: &f64| v.is_finite() && (0.0..=1.0).contains(v);
        if !unit(&self.transmission) { return Some("transmission is 0..1"); }
        if !(self.ior.is_finite() && (1.0..=2.5).contains(&self.ior)) { return Some("ior is 1..2.5"); }
        if !(self.thickness.is_finite() && self.thickness >= 0.0) { return Some("thickness is 0 or more"); }
        if !self.attenuation_color.iter().all(unit) { return Some("attenuation_color channels are 0..1"); }
        if !(self.attenuation_distance.is_finite() && self.attenuation_distance > 0.0) { return Some("attenuation_distance is more than 0"); }
        if !unit(&self.subsurface) { return Some("subsurface is 0..1"); }
        if !self.subsurface_color.iter().all(unit) { return Some("subsurface_color channels are 0..1"); }
        if !unit(&self.clearcoat_roughness) { return Some("clearcoat_roughness is 0..1"); }
        None
    }
}

#[derive(Clone, Debug)]
pub struct GlbPbrPrimitive {
    pub mesh: usize,
    pub primitive: usize,
    pub material: usize,
    pub colors: Vec<[f32; 4]>,
    pub tangents: Vec<[f32; 4]>,
}
fn floats(values: &[f64]) -> JsonValue {
    JsonValue::Array(values.iter().map(|v| JsonValue::F64(*v)).collect())
}
fn image(
    edit: &mut GlbRewrite,
    views: &mut Vec<JsonValue>,
    images: &mut Vec<JsonValue>,
    png: &[u8],
) -> Result<usize, GltfError> {
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") || png.len() > 64 * 1024 * 1024 {
        return Err(validation("invalid/oversized embedded PBR PNG"));
    }
    while edit.bin.len() % 4 != 0 {
        edit.bin.push(0);
    }
    let offset = edit.bin.len();
    edit.bin.extend_from_slice(png);
    let view = views.len();
    views.push(object([
        ("buffer", number(0)),
        ("byteOffset", number(offset)),
        ("byteLength", number(png.len())),
    ]));
    let index = images.len();
    images.push(object([
        ("bufferView", number(view)),
        ("mimeType", string("image/png")),
    ]));
    Ok(index)
}
fn texture(
    edit: &mut GlbRewrite,
    views: &mut Vec<JsonValue>,
    images: &mut Vec<JsonValue>,
    textures: &mut Vec<JsonValue>,
    sampler: usize,
    map: &GlbPbrTexture,
) -> Result<(JsonValue, Vec<JsonValue>), GltfError> {
    let source = image(edit, views, images, &map.png)?;
    let index = textures.len();
    textures.push(object([
        ("source", number(source)),
        ("sampler", number(sampler)),
    ]));
    let mut mips = Vec::new();
    if map.mip_pngs.len() > 32 {
        return Err(validation("too many PBR mip levels"));
    }
    for mip in &map.mip_pngs {
        mips.push(number(image(edit, views, images, mip)?));
    }
    Ok((
        object([("index", number(index)), ("texCoord", number(0))]),
        mips,
    ))
}
/// Replaces material assignments only on explicitly supplied primitives. All
/// source JSON/BIN data, skinning, animations and extensions remain intact.
/// `extras.makepadMips` stores embedded IMAGE indices for levels 1..N; ordinary
/// glTF clients use the standard level-zero images and sampler mip filtering.
pub fn augment_glb_pbr(
    input: &[u8],
    materials: &[GlbPbrMaterial],
    primitives: &[GlbPbrPrimitive],
) -> Result<Vec<u8>, GltfError> {
    augment_glb_pbr_with_optics(input, materials, &[], primitives)
}

/// [`augment_glb_pbr`] with each material's [`GlbOptics`] at the same index;
/// materials past the end of `optics` take the default.
pub fn augment_glb_pbr_with_optics(
    input: &[u8],
    materials: &[GlbPbrMaterial],
    optics: &[GlbOptics],
    primitives: &[GlbPbrPrimitive],
) -> Result<Vec<u8>, GltfError> {
    if optics.len() > materials.len() || optics.iter().any(|o| !o.valid()) {
        return Err(validation("invalid material optics"));
    }
    if materials.len() > 256 || primitives.len() > 4096 {
        return Err(validation("PBR augmentation count budget"));
    }
    let mut edit = GlbRewrite::begin(input)?;
    let mut views = edit.take_array("bufferViews")?;
    let mut accessors = edit.take_array("accessors")?;
    let mut images = edit.take_array("images")?;
    let mut textures = edit.take_array("textures")?;
    let mut samplers = edit.take_array("samplers")?;
    let mut old_materials = edit.take_array("materials")?;
    let first_material = old_materials.len();
    let sampler = samplers.len();
    samplers.push(object([
        ("magFilter", number(9729)),
        ("minFilter", number(9987)),
        ("wrapS", number(10497)),
        ("wrapT", number(10497)),
    ]));
    let mut extensions_used = std::collections::BTreeSet::new();
    for (index, m) in materials.iter().enumerate() {
        let optics = optics.get(index).copied().unwrap_or_default();
        if m.fur.is_some_and(|fur| !fur.valid()) {
            return Err(validation("invalid fur material"));
        }
        if m.shading.is_some_and(|s| !s.valid()) {
            return Err(validation("invalid shading material"));
        }
        if m.base_color
            .iter()
            .chain(&m.emissive)
            .chain([
                &m.metallic,
                &m.roughness,
                &m.occlusion_strength,
                &m.alpha_cutoff,
            ])
            .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
            || !m.normal_scale.is_finite()
            || m.normal_scale < 0.
            || !m.emissive_strength.is_finite()
            || m.emissive_strength < 0.
            || !["OPAQUE", "MASK", "BLEND"].contains(&m.alpha_mode.as_str())
        {
            return Err(validation("invalid PBR material factors"));
        }
        let mut root = HashMap::from([
            ("alphaMode".into(), string(&m.alpha_mode)),
            ("alphaCutoff".into(), JsonValue::F64(m.alpha_cutoff)),
            ("doubleSided".into(), JsonValue::Bool(m.double_sided)),
            ("emissiveFactor".into(), floats(&m.emissive)),
        ]);
        let mut pbr = HashMap::from([
            ("baseColorFactor".into(), floats(&m.base_color)),
            ("metallicFactor".into(), JsonValue::F64(m.metallic)),
            ("roughnessFactor".into(), JsonValue::F64(m.roughness)),
        ]);
        let mut mip_maps = HashMap::new();
        for (name, map) in [
            ("baseColorTexture", &m.base_color_texture),
            ("metallicRoughnessTexture", &m.metallic_roughness_texture),
            ("normalTexture", &m.normal_texture),
            ("occlusionTexture", &m.occlusion_texture),
            ("emissiveTexture", &m.emissive_texture),
        ] {
            if let Some(map) = map {
                let (mut info, mips) = texture(
                    &mut edit,
                    &mut views,
                    &mut images,
                    &mut textures,
                    sampler,
                    map,
                )?;
                if let JsonValue::Object(fields) = &mut info {
                    if name == "normalTexture" {
                        fields.insert("scale".into(), JsonValue::F64(m.normal_scale));
                    }
                    if name == "occlusionTexture" {
                        fields.insert("strength".into(), JsonValue::F64(m.occlusion_strength));
                    }
                }
                if name == "baseColorTexture" || name == "metallicRoughnessTexture" {
                    pbr.insert(name.into(), info);
                } else {
                    root.insert(name.into(), info);
                }
                if !mips.is_empty() {
                    mip_maps.insert(name.into(), JsonValue::Array(mips));
                }
            }
        }
        root.insert("pbrMetallicRoughness".into(), JsonValue::Object(pbr));
        let mut extras = HashMap::from([("makepadSurface".into(), JsonValue::Bool(true))]);
        if let Some(fur) = m.fur {
            extras.insert("makepadFur".into(), object([
                ("length", JsonValue::F64(fur.length)),
                ("density", JsonValue::F64(fur.density)),
                ("scale", JsonValue::F64(fur.scale)),
                ("seed", number(fur.seed as usize)),
            ]));
        }
        if let Some(s) = m.shading {
            let mut shading = object([
                ("wind", JsonValue::F64(s.wind)),
                ("clearcoat", JsonValue::F64(s.clearcoat)),
                ("flake", JsonValue::F64(s.flake)),
                ("impostor", JsonValue::F64(s.impostor)),
            ]);
            // Written only when set, so every older shaded material keeps
            // its bytes.
            if let (JsonValue::Object(o), true) = (&mut shading, s.rim > 0.0) {
                o.insert("rim".into(), JsonValue::F64(s.rim));
            }
            if let (JsonValue::Object(o), true) = (&mut shading, s.crown > 0.0) {
                o.insert("crown".into(), JsonValue::F64(1.0));
            }
            if let (JsonValue::Object(o), true) = (&mut shading, s.plate > 0.0) {
                o.insert("plate".into(), JsonValue::F64(s.plate));
            }
            if let (JsonValue::Object(o), true) = (&mut shading, optics.clearcoat_roughness != GlbOptics::default().clearcoat_roughness) {
                o.insert("clearcoat_roughness".into(), JsonValue::F64(optics.clearcoat_roughness));
            }
            if let (JsonValue::Object(o), Some(lamp)) = (&mut shading, s.lamp) {
                o.insert("lamp".into(), string(lamp.name()));
            }
            if let (JsonValue::Object(o), true) = (&mut shading, s.msdf > 0.0) {
                o.insert("msdf".into(), JsonValue::F64(s.msdf));
                o.insert("msdf_fill".into(), floats(&s.msdf_fill));
                o.insert("msdf_border".into(), floats(&s.msdf_border));
                o.insert("msdf_border_width".into(), JsonValue::F64(s.msdf_border_width));
                o.insert("msdf_range".into(), JsonValue::F64(s.msdf_range));
                if let Some(cells) = s.msdf_plate_cells { o.insert("msdf_plate_cells".into(), floats(&cells)); }
            }
            extras.insert("makepadShading".into(), shading);
        }
        if !mip_maps.is_empty() { extras.insert("makepadMips".into(), JsonValue::Object(mip_maps)); }
        root.insert("extras".into(), JsonValue::Object(extras));
        let mut extensions = HashMap::new();
        if m.emissive_strength != 1. {
            extensions.insert("KHR_materials_emissive_strength", object([
                ("emissiveStrength", JsonValue::F64(m.emissive_strength)),
            ]));
        }
        if optics.transmission > 0.0 {
            extensions.insert("KHR_materials_transmission", object([
                ("transmissionFactor", JsonValue::F64(optics.transmission)),
            ]));
        }
        if optics.transmission > 0.0 || (optics.ior - 1.5).abs() > 1e-4 {
            extensions.insert("KHR_materials_ior", object([("ior", JsonValue::F64(optics.ior))]));
        }
        if optics.thickness > 0.0 {
            extensions.insert("KHR_materials_volume", object([
                ("thicknessFactor", JsonValue::F64(optics.thickness)),
                ("attenuationColor", floats(&optics.attenuation_color)),
                ("attenuationDistance", JsonValue::F64(optics.attenuation_distance)),
            ]));
        }
        if optics.subsurface > 0.0 {
            extensions.insert("KHR_materials_diffuse_transmission", object([
                ("diffuseTransmissionFactor", JsonValue::F64(optics.subsurface)),
                ("diffuseTransmissionColorFactor", floats(&optics.subsurface_color)),
            ]));
        }
        if !extensions.is_empty() {
            extensions_used.extend(extensions.keys().copied());
            root.insert("extensions".into(), JsonValue::Object(extensions.into_iter().map(|(k, v)| (k.into(), v)).collect()));
        }
        old_materials.push(JsonValue::Object(root));
    }
    let mut meshes = edit.take_array("meshes")?;
    let mut assigned = std::collections::BTreeSet::new();
    for p in primitives {
        if p.material >= materials.len() || !assigned.insert((p.mesh, p.primitive)) {
            return Err(validation("PBR primitive assignment"));
        }
        let source = edit
            .document
            .meshes_slice()
            .get(p.mesh)
            .and_then(|m| m.primitives.get(p.primitive))
            .ok_or_else(|| validation("PBR primitive not found"))?;
        let position = source
            .attributes
            .get("POSITION")
            .ok_or_else(|| validation("PBR POSITION missing"))?;
        let count = edit
            .document
            .accessors_slice()
            .get(*position)
            .ok_or_else(|| validation("PBR position accessor"))?
            .count;
        let mut attrs = Vec::new();
        for (name, values) in [("COLOR_0", &p.colors), ("TANGENT", &p.tangents)] {
            if values.is_empty() {
                continue;
            }
            if values.len() != count || values.iter().flatten().any(|x| !x.is_finite()) {
                return Err(validation("PBR attribute dimensions"));
            }
            if name == "COLOR_0" && values.iter().flatten().any(|v| !(0.0..=1.0).contains(v)) {
                return Err(validation("PBR vertex color range"));
            }
            let bytes: Vec<u8> = values
                .iter()
                .flatten()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            let index = edit.append_accessor(
                &mut views,
                &mut accessors,
                &bytes,
                5126,
                count,
                "VEC4",
                false,
                Some(34962),
                None,
                None,
            );
            attrs.push((name, index));
        }
        let Some(JsonValue::Object(mesh)) = meshes.get_mut(p.mesh) else {
            return Err(validation("PBR mesh JSON"));
        };
        let Some(JsonValue::Array(ps)) = mesh.get_mut("primitives") else {
            return Err(validation("PBR primitive JSON"));
        };
        let Some(JsonValue::Object(primitive)) = ps.get_mut(p.primitive) else {
            return Err(validation("PBR primitive JSON"));
        };
        primitive.insert("material".into(), number(first_material + p.material));
        let Some(JsonValue::Object(attributes)) = primitive.get_mut("attributes") else {
            return Err(validation("PBR attributes JSON"));
        };
        for (name, index) in attrs {
            attributes.insert(name.into(), number(index));
        }
    }
    if !extensions_used.is_empty() {
        let used = edit.array_mut("extensionsUsed")?;
        for name in extensions_used {
            if !used.iter().any(|v| matches!(v, JsonValue::String(s) if s == name)) {
                used.push(string(name));
            }
        }
    }
    edit.put_array("bufferViews", views);
    edit.put_array("accessors", accessors);
    edit.put_array("images", images);
    edit.put_array("textures", textures);
    edit.put_array("samplers", samplers);
    edit.put_array("materials", old_materials);
    edit.put_array("meshes", meshes);
    edit.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_glb_bytes, write_glb_mesh};

    fn material() -> GlbPbrMaterial {
        GlbPbrMaterial {
            fur: None, shading: None, base_color: [1.0; 4], metallic: 0.0, roughness: 0.5,
            normal_scale: 1.0, occlusion_strength: 1.0, emissive: [0.0; 3], emissive_strength: 1.0,
            alpha_mode: "OPAQUE".into(), alpha_cutoff: 0.5, double_sided: false,
            base_color_texture: None, metallic_roughness_texture: None, normal_texture: None,
            occlusion_texture: None, emissive_texture: None,
        }
    }

    fn augment(material: GlbPbrMaterial, optics: &[GlbOptics]) -> (Vec<u8>, crate::GltfDocument) {
        let mesh = write_glb_mesh(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], &[0, 1, 2]);
        let primitives = [GlbPbrPrimitive { mesh: 0, primitive: 0, material: 0, colors: Vec::new(), tangents: Vec::new() }];
        let glb = augment_glb_pbr_with_optics(&mesh, &[material], optics, &primitives).unwrap();
        let document = parse_glb_bytes(&glb).unwrap().document;
        (glb, document)
    }

    #[test]
    fn optics_write_standard_extensions_and_declare_each_one() {
        let shading = GlbShading { clearcoat: 1.0, ..Default::default() };
        let optics = GlbOptics {
            transmission: 0.9, ior: 1.45, thickness: 0.02, attenuation_color: [0.5, 0.75, 0.25],
            attenuation_distance: 2.0, subsurface: 0.5, subsurface_color: [0.25, 1.0, 0.5], clearcoat_roughness: 0.3,
        };
        let (_, document) = augment(GlbPbrMaterial { emissive_strength: 4.0, shading: Some(shading), ..material() }, &[optics]);
        let out = document.materials_slice().last().unwrap();
        let extensions = out.extensions.as_ref().unwrap();
        let number = |name: &str, field: &str| extensions.key(name).unwrap().key(field).unwrap().as_f64().unwrap();
        assert_eq!(number("KHR_materials_emissive_strength", "emissiveStrength"), 4.0);
        assert_eq!(number("KHR_materials_transmission", "transmissionFactor"), 0.9);
        assert_eq!(number("KHR_materials_ior", "ior"), 1.45);
        assert_eq!(number("KHR_materials_volume", "thicknessFactor"), 0.02);
        assert_eq!(number("KHR_materials_volume", "attenuationDistance"), 2.0);
        assert_eq!(number("KHR_materials_diffuse_transmission", "diffuseTransmissionFactor"), 0.5);
        assert!(extensions.key("KHR_materials_volume").unwrap().key("attenuationColor").is_some());
        assert!(extensions.key("KHR_materials_diffuse_transmission").unwrap().key("diffuseTransmissionColorFactor").is_some());
        assert_eq!(out.extras.as_ref().unwrap().key("makepadShading").unwrap().key("clearcoat_roughness").unwrap().as_f64(), Some(0.3));
        let used = document.extensions_used.as_ref().unwrap();
        for name in ["KHR_materials_emissive_strength", "KHR_materials_transmission", "KHR_materials_ior", "KHR_materials_volume", "KHR_materials_diffuse_transmission"] {
            assert_eq!(used.iter().filter(|u| *u == name).count(), 1, "{name}");
        }
        assert_eq!(used.len(), 5);
    }

    #[test]
    fn default_optics_add_nothing() {
        let (plain, document) = augment(material(), &[]);
        assert_eq!(augment(material(), &[GlbOptics::default()]).0, plain);
        assert!(document.materials_slice().last().unwrap().extensions.is_none());
        assert!(document.extensions_used.as_ref().is_none_or(Vec::is_empty));
        // An index of refraction alone is written; the others stay absent.
        let (_, document) = augment(material(), &[GlbOptics { ior: 1.33, ..Default::default() }]);
        assert_eq!(document.extensions_used.as_ref().unwrap(), &["KHR_materials_ior"]);
        let mesh = write_glb_mesh(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], &[0, 1, 2]);
        let bad = GlbOptics { ior: 3.0, ..Default::default() };
        assert!(augment_glb_pbr_with_optics(&mesh, &[material()], &[bad], &[]).is_err());
    }
}
