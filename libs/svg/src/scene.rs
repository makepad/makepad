#![forbid(unsafe_code)]
//! SVG 2 scene nodes (`SvgSceneNode`, `SvgSceneKind`, `SvgTextSpan`) and the unresolved
//! element subtree (`UnresolvedNode`) used by `<use>` shadow instances. Re-exported from
//! `crate::document`.

use crate::animate::PreparedPathAnim;
use crate::document::{SvgAnimate, SvgAnimateTransform, SvgStyle, ViewBox};
use crate::path::VectorPath;
use crate::transform::{SvgTransformOp, Transform2d};
use crate::values::{PreserveAspectRatio, SvgLen};
// ---- Full SVG 2 Core v2 Scene Nodes ----

#[derive(Clone, Debug)]
pub struct SvgTextSpan {
    pub text: String,
    pub x: Option<SvgLen>,
    pub y: Option<SvgLen>,
    pub dx: Option<SvgLen>,
    pub dy: Option<SvgLen>,
    pub style: SvgStyle,
}

#[derive(Clone, Debug)]
pub enum SvgSceneKind {
    Group(Vec<SvgSceneNode>),
    NestedSvg {
        x: SvgLen,
        y: SvgLen,
        width: Option<SvgLen>,
        height: Option<SvgLen>,
        viewbox: Option<ViewBox>,
        preserve_aspect_ratio: PreserveAspectRatio,
        overflow_x_visible: bool,
        overflow_y_visible: bool,
        children: Vec<SvgSceneNode>,
    },
    Path { path: VectorPath },
    Rect {
        x: SvgLen,
        y: SvgLen,
        width: SvgLen,
        height: SvgLen,
        rx: Option<SvgLen>,
        ry: Option<SvgLen>,
    },
    Circle { cx: SvgLen, cy: SvgLen, r: SvgLen },
    Ellipse { cx: SvgLen, cy: SvgLen, rx: SvgLen, ry: SvgLen },
    Line { x1: SvgLen, y1: SvgLen, x2: SvgLen, y2: SvgLen },
    Polyline { points: Vec<(f32, f32)> },
    Polygon { points: Vec<(f32, f32)> },
    Use {
        href: String,
        x: SvgLen,
        y: SvgLen,
        width: Option<SvgLen>,
        height: Option<SvgLen>,
    },
    Text {
        x: SvgLen,
        y: SvgLen,
        dx: Option<SvgLen>,
        dy: Option<SvgLen>,
        text: String,
        spans: Vec<SvgTextSpan>,
    },
    Image {
        href: String,
        x: SvgLen,
        y: SvgLen,
        width: SvgLen,
        height: SvgLen,
        preserve_aspect_ratio: PreserveAspectRatio,
    },
    ForeignObject {
        x: SvgLen,
        y: SvgLen,
        width: SvgLen,
        height: SvgLen,
        /// The element as written in the source, open and close tags included.
        markup: String,
        /// `overflow: visible` (or `auto`): the content is not clipped to the element.
        overflow_visible: bool,
    },
}

#[derive(Clone, Debug)]
pub struct SvgSceneNode {
    pub id: Option<String>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub transform_ops: Vec<SvgTransformOp>,
    pub kind: SvgSceneKind,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
    pub prepared_path_anims: Vec<PreparedPathAnim>,
}

/// An element's cascaded properties, one value per name, sorted by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SvgProps(Vec<(String, String)>);

impl SvgProps {
    /// Keeps each name's last value in `cascade`, which runs from the lowest priority to the
    /// highest. Only the values kept are copied.
    pub fn from_cascade(mut cascade: Vec<(&str, &str)>) -> Self {
        // reversed, a stable sort puts each name's winner first
        cascade.reverse();
        cascade.sort_by_key(|(name, _)| *name);
        cascade.dedup_by_key(|(name, _)| *name);
        Self(cascade.into_iter().map(|(name, value)| (name.to_owned(), value.to_owned())).collect())
    }

    pub fn get(&self, name: &str) -> Option<&String> {
        let at = self.0.binary_search_by(|(k, _)| k.as_str().cmp(name)).ok()?;
        Some(&self.0[at].1)
    }
}

/// Unresolved element subtree stored in `defs.nodes_by_id` and `SvgSymbol` so `<use>`
/// shadow instances inherit `fill`/`stroke`/`color` from their `<use>` host per SVG 2.
#[derive(Clone, Debug, Default)]
pub struct UnresolvedNode {
    pub tag: String,
    pub id: Option<String>,
    pub attrs: Vec<(String, String)>,
    pub own_props: SvgProps,
    pub css_transform: Option<String>,
    pub text: String,
    /// A `<foreignObject>` element as written in the source; empty otherwise.
    pub markup: String,
    pub children: Vec<UnresolvedNode>,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

impl Drop for UnresolvedNode {
    fn drop(&mut self) {
        if self.children.is_empty() { return; }
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            stack.append(&mut node.children);
        }
    }
}

impl UnresolvedNode {
    pub fn attr(&self, name_lc: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == name_lc).map(|(_, v)| v.as_str())
    }
}
