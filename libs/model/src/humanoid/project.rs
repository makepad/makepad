// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0)
//! Read authoring settings from a project. No file, map or package
//! references in the project are opened.
#![forbid(unsafe_code)]

use super::{json, number, swatch, GarmentSpec, HumanoidSpec, Pose, SkinSpec, FABRICS, GARMENT_KINDS};
use crate::character::SpecTree;

#[derive(Clone, Copy)]
struct Project<'a>(&'a json::Value);
impl SpecTree for Project<'_> {
    fn get(&self, key: &str) -> Option<Self> {
        self.0.get(key).or_else(|| {
            if !key.contains('_') { return None; }
            let mut parts = key.split('_');
            let mut native = parts.next()?.to_string();
            for part in parts {
                let mut chars = part.chars();
                native.extend(chars.next()?.to_uppercase());
                native.push_str(chars.as_str());
            }
            self.0.get(&native)
        }).map(Self)
    }
    fn keys(&self) -> Option<Vec<String>> {
        let json::Value::Obj(fields) = self.0 else { return None; };
        let mut keys = Vec::new();
        for (key, _) in fields {
            if matches!(key.as_str(), "settings" | "version" | "format" | "wardrobe" | "controls" | "parameters"
                | "skinMelanin" | "skinWarmth" | "skinFlush" | "skinRoughness" | "skinNormal" | "skinFreckles"
                | "skinLines" | "skinScatter") { continue; }
            let mut field = String::new();
            for c in key.chars() {
                if c.is_ascii_uppercase() { field.push('_'); }
                field.push(c.to_ascii_lowercase());
            }
            keys.push(field);
        }
        Some(keys)
    }
    fn items(&self) -> Option<Vec<Self>> { self.0.as_arr().map(|a| a.iter().map(Self).collect()) }
    fn text(&self) -> Option<String> { self.0.as_str().map(String::from) }
    fn boolean(&self) -> Option<bool> { self.0.as_bool() }
    fn num(&self) -> Option<f64> {
        match self.0 { json::Value::Int(n) => Some(*n as f64), json::Value::F64(n) => Some(*n), _ => None }
    }
}

impl Project<'_> {
    /// The editor stores pigment as a signed adjustment around the base
    /// complexion. Its other material controls are percentages.
    fn pigment(&self, skin: &mut SkinSpec) {
        if let Some(v) = number(self, "skinMelanin") {
            let t = (v * 0.01).clamp(-1., 1.);
            let base = SkinSpec::default().melanin;
            skin.melanin = base + t * if t < 0. { base } else { 1. - base };
        }
        for (key, field, min) in [
            ("skinWarmth", &mut skin.warmth, -1.), ("skinFlush", &mut skin.redness, 0.),
            ("skinRoughness", &mut skin.roughness, 0.), ("skinNormal", &mut skin.pores, 0.),
            ("skinFreckles", &mut skin.freckles, 0.), ("skinLines", &mut skin.age, 0.),
            ("skinScatter", &mut skin.subsurface, 0.),
        ] {
            if let Some(v) = number(self, key) { *field = (v * 0.01).clamp(min, 1.); }
        }
    }

    fn wardrobe(&self, spec: &mut HumanoidSpec) -> Result<(), String> {
        let Some(items) = self.get("wardrobe").and_then(|v| v.get("items")) else { return Ok(()); };
        let items = items.items().ok_or("expected an array of wardrobe items")?;
        let mut outfit = Vec::new();
        for item in &items {
            if item.get("visible").and_then(|v| v.boolean()) == Some(false) { continue; }
            let Some(name) = item.get("type").and_then(|v| v.text()) else { continue; };
            let kind = match name.as_str() {
                "sweater" => "foldover_sweater", "knitCrew" => "sweater",
                "shirt" => "tank", "sandShorts" => "shorts", "sandTop" => "tshirt",
                "skirt" => "pleated_skirt",
                k if GARMENT_KINDS.contains(&k) => k,
                _ => {
                    spec.warnings.push(format!("humanoid: skipped unsupported wardrobe item '{name}'"));
                    continue;
                }
            };
            let mut garment = GarmentSpec::new(kind);
            if let Some(regions) = item.get("regions") {
                if let Some(whole) = regions.get("whole") {
                    if let Some(fabric) = whole.get("fabric").and_then(|v| v.text()) {
                        garment.material = match fabric.as_str() {
                            "woven" => "cotton".into(), "jersey" => "knit".into(),
                            k if FABRICS.contains(&k) => fabric,
                            _ => garment.material,
                        };
                    }
                    if let Some(fit) = whole.get("fit") {
                        if let Some(v) = number(&fit, "ease") { garment.ease = (v * 0.01).clamp(-1., 1.); }
                    }
                }
                let dye = |region| regions.get(region)?.get("material").and_then(|m| swatch(&m, "color"));
                garment.color = dye("bodice").or_else(|| dye("jersey")).or_else(|| dye("whole")).unwrap_or(garment.color);
                garment.accent_color = dye("waistband").or_else(|| dye("cuffs")).unwrap_or(garment.accent_color);
                if let Some(fit) = regions.get("sleeves").and_then(|v| v.get("fit")) {
                    garment.sleeve = number(&fit, "length").map(|v| (v * 0.01).clamp(0., 1.));
                }
            }
            outfit.push(garment);
        }
        if !outfit.is_empty() || items.is_empty() { spec.outfit = outfit; }
        Ok(())
    }
}

impl HumanoidSpec {
    /// Import the supported controls of a Humanoit project or a standalone
    /// settings object. The latter can use Splash-style snake_case names.
    pub fn from_humanoit_json(source: &str) -> Result<Self, String> {
        let root = json::parse_depth(source.as_bytes(), json::TOOL_JSON_DEPTH)?;
        let project = root.get("project").unwrap_or(&root);
        let project = project.get("character").unwrap_or(project);
        if !matches!(project, json::Value::Obj(_)) { return Err("expected a Humanoit project object".into()); }
        let mut spec = Self::default();
        for values in [project.get("settings"), Some(project)].into_iter().flatten() {
            let view = Project(values);
            spec.apply(&view)?;
            for container in [Some(values), values.get("body")].into_iter().flatten() {
                if let Some(params) = container.get("values").or_else(|| container.get("parameters")).or_else(|| container.get("controls")) {
                    if matches!(params, json::Value::Obj(_)) {
                        spec.apply(&Project(params))?;
                        Project(params).pigment(&mut spec.skin);
                    }
                }
            }
            if let Some(name) = values.get("body").and_then(|v| v.get("pose")).and_then(json::Value::as_str) {
                spec.pose = Pose::parse(name).ok_or_else(|| format!("unknown humanoid pose '{name}'"))?;
            }
            for skin in [Some(view), view.get("skin"), view.get("skin").and_then(|s| s.get("values"))].into_iter().flatten() {
                skin.pigment(&mut spec.skin);
            }
            if view.get("outfit").is_none() { view.wardrobe(&mut spec)?; }
        }
        Ok(spec)
    }
}
