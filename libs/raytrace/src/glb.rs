//! GLB/glTF → `SceneInput`: every mesh primitive under every node, with node
//! transforms flattened, PBR metallic-roughness materials (masks, normal and
//! metallic-roughness maps, the transmission family of extensions), embedded
//! images decoded into the atlas list. Y-up (glTF's law).

use crate::scene::{Camera, Image, Material, SceneInput, Sun};
use makepad_draw::image_cache::ImageBuffer;
use makepad_draw::*;
use makepad_gltf::{decode_mesh_primitive, load_image_bytes, GltfMaterial, GltfNode, LoadedGltf};

/// The extensions this loader reads; anything else a file requires is reported.
const SUPPORTED_EXTENSIONS: [&str; 5] = [
    "KHR_materials_diffuse_transmission",
    "KHR_materials_emissive_strength",
    "KHR_materials_ior",
    "KHR_materials_transmission",
    "KHR_materials_volume",
];

pub fn load_glb(path: &std::path::Path) -> Result<SceneInput, String> {
    let loaded = makepad_gltf::load_gltf_from_path(path).map_err(|e| format!("{e:?}"))?;
    scene_from_gltf(&loaded)
}

pub fn scene_from_gltf(loaded: &LoadedGltf) -> Result<SceneInput, String> {
    let doc = &loaded.document;
    let mut scene = SceneInput { up: vec3f(0.0, 1.0, 0.0), ..Default::default() };

    // Images (decode lazily: only the ones a material references).
    let mut image_slot: Vec<Option<usize>> = vec![None; doc.images_slice().len()];
    let mut image_of_texture = |scene: &mut SceneInput, tex: usize| -> Option<usize> {
        let src = doc.textures_slice().get(tex)?.source?;
        if let Some(slot) = image_slot.get(src).copied().flatten() {
            return Some(slot);
        }
        let bytes = load_image_bytes(loaded, src).ok()?;
        let buf = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
            ImageBuffer::from_png(&bytes).ok()?
        } else {
            ImageBuffer::from_jpg(&bytes).ok()?
        };
        scene.images.push(Image { width: buf.width, height: buf.height, data: buf.data });
        let slot = scene.images.len() - 1;
        image_slot[src] = Some(slot);
        Some(slot)
    };

    for name in doc.extensions_required.iter().flatten() {
        if !SUPPORTED_EXTENSIONS.contains(&name.as_str()) {
            log!("raytrace glb: required extension {name} is not supported");
        }
    }
    if doc.extensions_used.iter().flatten().any(|name| name == "KHR_texture_transform") {
        log!("raytrace glb: KHR_texture_transform is not supported; textures use the plain UVs");
    }

    // Materials.
    for (i, m) in doc.materials_slice().iter().enumerate() {
        let mut mat = material_factors(i, m)?;
        let pbr = m.pbr_metallic_roughness.as_ref();
        if let Some(t) = pbr.and_then(|p| p.base_color_texture.as_ref()) {
            if t.tex_coord.unwrap_or(0) != 0 {
                log!("raytrace glb: material {i}: base colour texture uses TEXCOORD_0");
            }
            mat.texture = image_of_texture(&mut scene, t.index);
        }
        if let Some(t) = &m.normal_texture {
            if t.tex_coord.unwrap_or(0) != 0 {
                log!("raytrace glb: material {i}: normal texture on a second UV set is not supported");
            } else {
                mat.normal_texture = image_of_texture(&mut scene, t.index);
                mat.normal_scale = t.scale.unwrap_or(1.0);
            }
        }
        if let Some(t) = pbr.and_then(|p| p.metallic_roughness_texture.as_ref()) {
            if t.tex_coord.unwrap_or(0) != 0 {
                log!("raytrace glb: material {i}: metallic-roughness texture on a second UV set is not supported");
            } else {
                mat.metal_rough_texture = image_of_texture(&mut scene, t.index);
            }
        }
        scene.materials.push(mat);
    }
    // The material of primitives without a valid one, added when first used.
    let mut default_mat = None;

    // Nodes.
    let roots: Vec<usize> = match doc.scenes_slice().first().and_then(|s| s.nodes.clone()) {
        Some(n) => n,
        None => (0..doc.nodes_slice().len()).collect(),
    };
    fn node_matrix(n: &GltfNode) -> Mat4f {
        if let Some(m) = n.matrix {
            return Mat4f { v: m };
        }
        let t = n.translation.unwrap_or([0.0; 3]);
        let r = n.rotation.unwrap_or([0.0, 0.0, 0.0, 1.0]);
        let s = n.scale.unwrap_or([1.0; 3]);
        let (x, y, z, w) = (r[0], r[1], r[2], r[3]);
        // Column-major TRS.
        let m = [
            (1.0 - 2.0 * (y * y + z * z)) * s[0], (2.0 * (x * y + z * w)) * s[0], (2.0 * (x * z - y * w)) * s[0], 0.0,
            (2.0 * (x * y - z * w)) * s[1], (1.0 - 2.0 * (x * x + z * z)) * s[1], (2.0 * (y * z + x * w)) * s[1], 0.0,
            (2.0 * (x * z + y * w)) * s[2], (2.0 * (y * z - x * w)) * s[2], (1.0 - 2.0 * (x * x + y * y)) * s[2], 0.0,
            t[0], t[1], t[2], 1.0,
        ];
        Mat4f { v: m }
    }
    let mut stack: Vec<(usize, Mat4f)> = roots.iter().map(|&n| (n, Mat4f::identity())).collect();
    let mut visited = 0usize;
    while let Some((ni, parent)) = stack.pop() {
        visited += 1;
        if visited > 100_000 {
            break;
        }
        let Some(node) = doc.nodes_slice().get(ni) else { continue };
        let world = Mat4f::mul(&parent, &node_matrix(node));
        if let Some(children) = &node.children {
            for &c in children {
                stack.push((c, world));
            }
        }
        let Some(mi) = node.mesh else { continue };
        let Some(mesh) = doc.meshes_slice().get(mi) else { continue };
        for pi in 0..mesh.primitives.len() {
            let Ok(prim) = decode_mesh_primitive(loaded, mi, pi) else { continue };
            let xf = |p: [f32; 3]| {
                let v = world.transform_vec4(vec4(p[0], p[1], p[2], 1.0));
                [v.x, v.y, v.z]
            };
            let positions: Vec<[f32; 3]> = prim.positions.iter().map(|&p| xf(p)).collect();
            let normal_matrix = NormalMatrix::new(&world);
            let normals: Option<Vec<[f32; 3]>> = prim.normals.as_ref().map(|ns| {
                ns.iter().map(|&n| normal_matrix.transform(n)).collect()
            });
            let mut indices = prim.indices;
            if normal_matrix.mirrored {
                // Keep the winding counter-clockwise from the authored front.
                for tri in indices.chunks_exact_mut(3) {
                    tri.swap(1, 2);
                }
            }
            let mat = match prim.material.filter(|&m| m < doc.materials_slice().len()) {
                Some(m) => m as u32,
                None => *default_mat.get_or_insert_with(|| {
                    scene.materials.push(Material::default());
                    scene.materials.len() as u32 - 1
                }),
            };
            scene.push_mesh(&positions, normals.as_deref(), prim.texcoords0.as_deref(), &indices, mat);
        }
    }
    if scene.materials.is_empty() {
        scene.materials.push(Material::default());
    }
    scene.ensure_normals();

    // A camera that frames the whole thing from the front-right, sun high.
    let (lo, hi) = scene.bounds();
    let center = (lo + hi) * 0.5;
    let radius = (hi - lo).length() * 0.5;
    let fov = 40.0f32.to_radians();
    let dist = radius / (fov * 0.5).tan() * 1.1;
    scene.camera = Camera {
        pos: center + vec3f(0.6, 0.35, 0.75).normalize() * dist,
        target: center,
        up: vec3f(0.0, 1.0, 0.0),
        fov_y: fov,
        focus_dist: dist,
        f_stop: 8.0,
        ..Default::default()
    };
    scene.sun = Sun::default();
    Ok(scene)
}

/// Every factor of one material; textures are resolved by the caller.
fn material_factors(i: usize, m: &GltfMaterial) -> Result<Material, String> {
    let extension = |name: &str| m.extensions.as_ref().and_then(|ext| ext.key(name));
    let number = |name: &str, field: &str| -> Result<Option<f32>, String> {
        let Some(value) = extension(name).and_then(|ext| ext.key(field)) else { return Ok(None) };
        match value.as_f64().map(|v| v as f32) {
            Some(v) if v.is_finite() => Ok(Some(v)),
            _ => Err(format!("material {i}: {name}.{field} is not a finite number")),
        }
    };
    let color = |name: &str, field: &str| -> Result<Option<[f32; 3]>, String> {
        let Some(value) = extension(name).and_then(|ext| ext.key(field)) else { return Ok(None) };
        let bad = || format!("material {i}: {name}.{field} is not three finite numbers");
        let values = value.as_array().filter(|v| v.len() == 3).ok_or_else(bad)?;
        let mut rgb = [0.0; 3];
        for (out, v) in rgb.iter_mut().zip(values) {
            *out = v.as_f64().map(|v| v as f32).filter(|v| v.is_finite()).ok_or_else(bad)?.clamp(0.0, 1.0);
        }
        Ok(Some(rgb))
    };
    if let Some(shading) = m.extensions.as_ref() {
        if let Some(members) = shading.as_object() {
            for (name, ext) in members {
                if ext.as_object().is_some_and(|fields| fields.keys().any(|k| k.ends_with("Texture"))) {
                    log!("raytrace glb: material {i}: the textures of {name} are not supported");
                }
            }
        }
    }
    let coat = number("KHR_materials_clearcoat", "clearcoatFactor")?.or_else(|| {
        let coat = m.extras.as_ref()?.key("makepadShading")?.key("clearcoat")?;
        coat.as_f64().map(|v| v as f32)
    });
    if coat.is_some_and(|c| c > 0.0) {
        log!("raytrace glb: material {i}: clear coat is not supported");
    }

    let pbr = m.pbr_metallic_roughness.as_ref();
    let base = pbr.and_then(|p| p.base_color_factor).unwrap_or([1.0, 1.0, 1.0, 1.0]);
    let strength = number("KHR_materials_emissive_strength", "emissiveStrength")?.unwrap_or(1.0);
    if strength < 0.0 {
        return Err(format!("material {i}: KHR_materials_emissive_strength.emissiveStrength is negative"));
    }
    let mut mat = Material {
        albedo: [base[0], base[1], base[2]],
        base_alpha: base[3],
        roughness: pbr.and_then(|p| p.roughness_factor).unwrap_or(1.0),
        emission: m.emissive_factor.unwrap_or([0.0; 3]).map(|e| e * strength),
        two_sided: m.double_sided.unwrap_or(false),
        ..Default::default()
    };
    // glTF's metallic default is 1.0, which turns untextured Kenney props into
    // chrome; trust it only when the file shows it was authored for PBR.
    let authored_pbr = pbr.is_some_and(|p| p.metallic_roughness_texture.is_some())
        || ["KHR_materials_volume", "KHR_materials_diffuse_transmission", "KHR_materials_emissive_strength"]
            .iter()
            .any(|name| extension(name).is_some());
    mat.metal = pbr
        .and_then(|p| p.metallic_factor)
        .unwrap_or(if authored_pbr { 1.0 } else { 0.0 })
        .clamp(0.0, 1.0);
    if m.alpha_mode.as_deref() == Some("MASK") {
        mat.alpha_cutoff = Some(m.alpha_cutoff.unwrap_or(0.5));
    }
    if extension("KHR_materials_transmission").is_some() {
        mat.transmission = number("KHR_materials_transmission", "transmissionFactor")?
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
    } else if m.alpha_mode.as_deref() == Some("BLEND") && base[3] < 0.99 {
        // Alpha-blend glazing is a window.
        mat.transmission = (1.0 - base[3]).clamp(0.0, 1.0);
        mat.roughness = 0.0;
    }
    if let Some(ior) = number("KHR_materials_ior", "ior")? {
        if ior >= 1.0 {
            mat.ior = ior;
        } else {
            log!("raytrace glb: material {i}: index of refraction {ior} is not supported");
        }
    }
    // The tracer models architectural glazing as a thin sheet.
    mat.two_sided |= mat.transmission > 0.0;

    let thickness = number("KHR_materials_volume", "thicknessFactor")?.unwrap_or(0.0);
    if thickness < 0.0 {
        return Err(format!("material {i}: KHR_materials_volume.thicknessFactor is negative"));
    }
    mat.solid = thickness > 0.0;
    let tint = color("KHR_materials_volume", "attenuationColor")?.unwrap_or([1.0; 3]);
    if let Some(distance) = number("KHR_materials_volume", "attenuationDistance")? {
        if distance <= 0.0 {
            return Err(format!("material {i}: KHR_materials_volume.attenuationDistance is not positive"));
        }
        mat.absorption = tint.map(|c| c.powf(1.0 / distance));
    }

    mat.subsurface = number("KHR_materials_diffuse_transmission", "diffuseTransmissionFactor")?
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    mat.subsurface_color = color("KHR_materials_diffuse_transmission", "diffuseTransmissionColorFactor")?
        .unwrap_or([1.0; 3]);
    if mat.solid && mat.subsurface > 0.0 {
        log!("raytrace glb: material {i}: diffuse transmission through a thick volume is not supported");
        mat.subsurface = 0.0;
    }
    Ok(mat)
}

/// How a node transform carries normals: the matrix itself for a proper
/// similarity, its signed cofactors otherwise.
struct NormalMatrix {
    columns: [Vec3f; 3],
    mirrored: bool,
}

impl NormalMatrix {
    fn new(world: &Mat4f) -> Self {
        let v = &world.v;
        let c0 = vec3f(v[0], v[1], v[2]);
        let c1 = vec3f(v[4], v[5], v[6]);
        let c2 = vec3f(v[8], v[9], v[10]);
        let det = c0.dot(Vec3f::cross(c1, c2));
        let (l0, l1, l2) = (c0.dot(c0), c1.dot(c1), c2.dot(c2));
        let slack = 1.0e-5 * l0.max(l1).max(l2);
        let similarity = (l0 - l1).abs() <= slack
            && (l0 - l2).abs() <= slack
            && c0.dot(c1).abs() <= slack
            && c0.dot(c2).abs() <= slack
            && c1.dot(c2).abs() <= slack;
        let columns = if similarity && det > 0.0 {
            [c0, c1, c2]
        } else {
            let sign = if det < 0.0 { -1.0 } else { 1.0 };
            [Vec3f::cross(c1, c2) * sign, Vec3f::cross(c2, c0) * sign, Vec3f::cross(c0, c1) * sign]
        };
        Self { columns, mirrored: det < 0.0 }
    }

    fn transform(&self, n: [f32; 3]) -> [f32; 3] {
        let [c0, c1, c2] = self.columns;
        let v = c0 * n[0] + c1 * n[1] + c2 * n[2];
        let l = v.dot(v).sqrt();
        if l > 0.0 {
            [v.x / l, v.y / l, v.z / l]
        } else {
            [0.0; 3]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-triangle GLB around `extra`, the document's members after `meshes`; the triangle
    /// faces +z and is placed by `node`.
    fn glb(node: &str, extra: &str) -> Result<SceneInput, String> {
        let mut bin = Vec::new();
        for v in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, 1.0], [0.0, 0.0, 1.0]] {
            v.iter().for_each(|c| bin.extend(c.to_le_bytes()));
        }
        let mut json = format!(
            r#"{{"asset":{{"version":"2.0"}},"buffers":[{{"byteLength":72}}],
            "bufferViews":[{{"buffer":0,"byteLength":36}},{{"buffer":0,"byteOffset":36,"byteLength":36}}],
            "accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}},{{"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"}}],
            "meshes":[{{"primitives":[{{"attributes":{{"POSITION":0,"NORMAL":1}},"material":0}},{{"attributes":{{"POSITION":0}}}}]}}],
            "nodes":[{{"mesh":0{node}}}],{extra}}}"#
        );
        while json.len() % 4 != 0 {
            json.push(' ');
        }
        let mut out = Vec::new();
        for word in [0x4654_6C67u32, 2, (12 + 8 + json.len() + 8 + bin.len()) as u32, json.len() as u32, 0x4E4F_534A] {
            out.extend(word.to_le_bytes());
        }
        out.extend(json.bytes());
        for word in [bin.len() as u32, 0x004E_4942] {
            out.extend(word.to_le_bytes());
        }
        out.extend(&bin);
        scene_from_gltf(&makepad_gltf::load_gltf_from_bytes(&out, None).map_err(|e| format!("{e:?}"))?)
    }

    #[test]
    fn the_model_writers_optics_load_back() {
        use makepad_gltf::{augment_glb_pbr_with_optics, GlbOptics, GlbPbrMaterial, GlbPbrPrimitive};
        let material = GlbPbrMaterial {
            fur: None, shading: None, base_color: [0.5, 0.25, 1.0, 0.75], metallic: 0.0, roughness: 0.2,
            normal_scale: 1.0, occlusion_strength: 1.0, emissive: [1.0, 0.5, 0.0], emissive_strength: 4.0,
            alpha_mode: "MASK".into(), alpha_cutoff: 0.25, double_sided: true,
            base_color_texture: None, metallic_roughness_texture: None, normal_texture: None,
            occlusion_texture: None, emissive_texture: None,
        };
        let optics = GlbOptics {
            transmission: 0.5, ior: 1.25, thickness: 0.1, attenuation_color: [0.5, 0.25, 1.0],
            attenuation_distance: 2.0, subsurface: 0.0, subsurface_color: [1.0; 3], clearcoat_roughness: 0.08,
        };
        let leaf = GlbOptics { subsurface: 0.5, subsurface_color: [0.25, 1.0, 0.5], ..Default::default() };
        let mesh = makepad_gltf::write_glb_mesh(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], &[0, 1, 2]);
        let load = |optics: GlbOptics| {
            let primitives = [GlbPbrPrimitive { mesh: 0, primitive: 0, material: 0, colors: Vec::new(), tangents: Vec::new() }];
            let bytes = augment_glb_pbr_with_optics(&mesh, &[material.clone()], &[optics], &primitives).unwrap();
            let scene = scene_from_gltf(&makepad_gltf::load_gltf_from_bytes(&bytes, None).unwrap()).unwrap();
            scene.materials[scene.tri_material[0] as usize].clone()
        };
        let solid = load(optics);
        assert_eq!(solid.emission, [4.0, 2.0, 0.0], "the strength applies once");
        assert_eq!((solid.alpha_cutoff, solid.base_alpha, solid.two_sided), (Some(0.25), 0.75, true));
        assert_eq!((solid.transmission, solid.ior, solid.solid), (0.5, 1.25, true));
        for (got, want) in solid.absorption.iter().zip([0.5f32, 0.25, 1.0]) {
            assert!((got - want.sqrt()).abs() < 1.0e-6, "transmittance per unit length");
        }
        let leaf = load(leaf);
        assert_eq!((leaf.subsurface, leaf.subsurface_color, leaf.solid), (0.5, [0.25, 1.0, 0.5], false));
    }

    #[test]
    fn extensions_map_to_material_fields() {
        // As the model writer emits them, with integers where JSON allows.
        let scene = glb("", r#""materials":[{"pbrMetallicRoughness":{"baseColorFactor":[0.5,0.25,1,0.75],"roughnessFactor":0.2},
            "emissiveFactor":[1,0.5,0],"alphaMode":"MASK","alphaCutoff":0.25,"extensions":{
            "KHR_materials_emissive_strength":{"emissiveStrength":4},
            "KHR_materials_transmission":{"transmissionFactor":1},
            "KHR_materials_ior":{"ior":1.33},
            "KHR_materials_volume":{"thicknessFactor":0.02,"attenuationColor":[0.25,1,0.5],"attenuationDistance":2},
            "KHR_materials_diffuse_transmission":{"diffuseTransmissionFactor":0.5,"diffuseTransmissionColorFactor":[0.2,1,0.4]}}}]"#).unwrap();
        let m = &scene.materials[0];
        assert_eq!((m.emission, m.base_alpha, m.alpha_cutoff), ([4.0, 2.0, 0.0], 0.75, Some(0.25)));
        assert_eq!((m.transmission, m.ior, m.solid, m.two_sided, m.metal), (1.0, 1.33, true, true, 1.0));
        assert_eq!(m.absorption, [0.5, 1.0, 0.5f32.sqrt()]);
        assert_eq!(m.subsurface, 0.0, "not through a thick volume");
        assert_eq!(m.subsurface_color, [0.2, 1.0, 0.4]);
        assert_eq!(scene.materials.len(), 2, "the primitive without a material takes the default");
        assert_eq!(scene.materials[1], Material::default());
        assert_eq!(scene.tri_material.iter().filter(|&&m| m == 1).count(), 1);
    }

    #[test]
    fn defaults_and_invalid_values() {
        let scene = glb("", r#""materials":[{"alphaMode":"BLEND","pbrMetallicRoughness":{"baseColorFactor":[1,1,1,0.25]}}]"#).unwrap();
        let m = &scene.materials[0];
        assert_eq!((m.transmission, m.roughness, m.metal, m.two_sided, m.solid), (0.75, 0.0, 0.0, true, false));
        assert_eq!((m.alpha_cutoff, m.absorption, m.subsurface), (None, [1.0; 3], 0.0));
        // An explicit zero transmission is kept; the blend window is not assumed.
        let scene = glb("", r#""materials":[{"alphaMode":"BLEND","pbrMetallicRoughness":{"baseColorFactor":[1,1,1,0.25]},
            "extensions":{"KHR_materials_transmission":{"transmissionFactor":0}}}]"#).unwrap();
        assert_eq!((scene.materials[0].transmission, scene.materials[0].two_sided), (0.0, false));
        for bad in [
            r#""KHR_materials_volume":{"attenuationDistance":0}"#,
            r#""KHR_materials_volume":{"thicknessFactor":-1}"#,
            r#""KHR_materials_volume":{"attenuationColor":[1,1]}"#,
            r#""KHR_materials_ior":{"ior":"glass"}"#,
            r#""KHR_materials_emissive_strength":{"emissiveStrength":-2}"#,
        ] {
            let error = glb("", &format!(r#""materials":[{{"extensions":{{{bad}}}}}]"#)).unwrap_err();
            assert!(error.starts_with("material 0: KHR_"), "{error}");
        }
    }

    #[test]
    fn mirrored_and_sheared_nodes_keep_normals_on_the_front() {
        let material = r#""materials":[{}]"#;
        for node in ["", r#","scale":[-1,1,1]"#, r#","scale":[2,1,3]"#, r#","matrix":[1,0,0,0, 0,1,0,0, 1,0,1,0, 0,0,0,1]"#] {
            let scene = glb(node, material).unwrap();
            for tri in scene.indices.chunks_exact(3) {
                let p = |i: u32| {
                    let v = scene.positions[i as usize];
                    vec3f(v[0], v[1], v[2])
                };
                let geometric = Vec3f::cross(p(tri[1]) - p(tri[0]), p(tri[2]) - p(tri[0])).normalize();
                for &i in tri {
                    let n = scene.normals[i as usize];
                    assert!((vec3f(n[0], n[1], n[2]) - geometric).length() < 1.0e-5, "{node}: {n:?} vs {geometric:?}");
                }
            }
        }
    }
}
