#![forbid(unsafe_code)]
//! SVG 2 defs resources (`<clipPath>`, `<mask>`, `<pattern>`, `<symbol>`, `<view>`, filters)
//! and the legacy filter compat types. Re-exported from `crate::document`.

use crate::document::{SvgGradient, SvgNode, ViewBox};
use crate::filter::SvgFilterDef;
use crate::scene::{SvgSceneNode, UnresolvedNode};
use crate::transform::Transform2d;
use crate::values::{PreserveAspectRatio, SvgLen, SvgUnits};
use std::collections::HashMap;
// ---- Legacy Filter Compat ----

#[derive(Clone, Debug)]
pub struct SvgFilter {
    pub id: String,
    pub effects: Vec<SvgFilterEffect>,
}

#[derive(Clone, Debug)]
pub enum SvgFilterEffect {
    DropShadow {
        dx: f32,
        dy: f32,
        std_dev: f32,
        color: (f32, f32, f32, f32),
    },
}

// ---- SVG 2 Defs Resources ----

#[derive(Clone, Debug)]
pub struct SvgClipPath {
    pub id: String,
    pub units: SvgUnits,
    pub transform: Transform2d,
    pub clip_path: Option<String>,
    pub children: Vec<SvgSceneNode>,
}

#[derive(Clone, Debug)]
pub struct SvgMaskDef {
    pub id: String,
    pub units: SvgUnits,
    pub content_units: SvgUnits,
    pub luminance: bool,
    pub x: SvgLen,
    pub y: SvgLen,
    pub width: SvgLen,
    pub height: SvgLen,
    pub children: Vec<SvgSceneNode>,
}

#[derive(Clone, Debug)]
pub struct SvgPattern {
    pub id: String,
    pub units: SvgUnits,
    pub content_units: SvgUnits,
    pub units_explicit: Option<SvgUnits>,
    pub content_units_explicit: Option<SvgUnits>,
    pub x: Option<SvgLen>,
    pub y: Option<SvgLen>,
    pub width: Option<SvgLen>,
    pub height: Option<SvgLen>,
    pub viewbox: Option<ViewBox>,
    pub preserve_aspect_ratio: Option<PreserveAspectRatio>,
    pub transform: Option<Transform2d>,
    pub href: Option<String>,
    pub children: Vec<SvgSceneNode>,
}

#[derive(Clone, Debug)]
pub struct SvgSymbol {
    pub id: String,
    pub viewbox: Option<ViewBox>,
    pub children: Vec<SvgNode>,
    pub preserve_aspect_ratio: PreserveAspectRatio,
    pub scene_children: Vec<SvgSceneNode>,
    pub unresolved: Vec<UnresolvedNode>,
}

#[derive(Clone, Debug)]
pub struct SvgDefNode {
    pub id: String,
    pub unresolved: UnresolvedNode,
    pub scene: SvgSceneNode,
}

#[derive(Clone, Debug)]
pub struct SvgView {
    pub id: String,
    pub viewbox: Option<ViewBox>,
    pub preserve_aspect_ratio: Option<PreserveAspectRatio>,
}

/// Resources by `id`. The hasher is seeded per process, unlike FxHash, so a hostile document can't
/// name ids that all collide.
pub type SvgIdMap<T> = HashMap<String, T, foldhash::fast::RandomState>;

#[derive(Clone, Debug, Default)]
pub struct SvgDefs {
    pub gradients: SvgIdMap<SvgGradient>,
    pub symbols: SvgIdMap<SvgSymbol>,
    pub filters: SvgIdMap<SvgFilter>,
    pub filter_defs: SvgIdMap<SvgFilterDef>,
    pub clip_paths: SvgIdMap<SvgClipPath>,
    pub masks: SvgIdMap<SvgMaskDef>,
    pub patterns: SvgIdMap<SvgPattern>,
    pub nodes_by_id: SvgIdMap<SvgDefNode>,
}

impl SvgDefs {
    /// True when no reusable SVG resources (`<defs>` entries or named nodes) were defined.
    pub fn is_empty(&self) -> bool {
        self.gradients.is_empty()
            && self.symbols.is_empty()
            && self.filters.is_empty()
            && self.filter_defs.is_empty()
            && self.clip_paths.is_empty()
            && self.masks.is_empty()
            && self.patterns.is_empty()
            && self.nodes_by_id.is_empty()
    }
}
