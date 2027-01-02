#![forbid(unsafe_code)]
//! CSS Viewport. Layout and paint share a coordinate system, while the
//! cascaded values used for inheritance and CSSOM remain in local CSS pixels.

use crate::style::*;
use crate::{CalcNode, LengthOrAuto, LengthPercentage, TrackBreadth, TrackEntry, TrackSize, TransformOp};
use makepad_web_types::EdgeSizes;
use std::sync::Arc;

impl BoxStyle {
    pub fn zoom(&self) -> f64 {
        self.ext.as_ref().and_then(|e| e.extra(PropId::Zoom))
            .and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite() && *v > 0.0).unwrap_or(1.0)
    }
}

impl InheritedStyle {
    pub fn effective_zoom(&self) -> f64 {
        self.ext.as_ref().and_then(|e| e.effective_zoom).unwrap_or(1.0)
    }
}

impl ComputedStyle {
    /// Apply once to the box builder's copy, before intrinsic measurement.
    pub fn zoom_for_layout(&mut self, scale: f32) {
        if scale == 1.0 && self.inherited.effective_zoom() as f32 == scale { return }
        let z = Zoom(scale);
        let i = Arc::make_mut(&mut self.inherited);
        if i.effective_zoom() as f32 != scale {
            Arc::make_mut(i.ext.get_or_insert_with(Default::default)).effective_zoom = Some(f64::from(scale));
        }
        if scale == 1.0 { return }
        i.font_size *= scale;
        i.root_font_size *= scale;
        i.root_line_height *= scale;
        if let LineHeight::Px(h) = &mut i.line_height { *h *= scale; }
        if let TabSize::Px(t) = &mut i.tab_size { *t *= scale; }
        i.letter_spacing *= scale;
        i.word_spacing *= scale;
        i.border_spacing_h *= scale;
        i.border_spacing_v *= scale;
        z.length(&mut i.text_indent);
        if !i.text_shadow.is_empty() {
            for s in Arc::make_mut(&mut i.text_shadow) {
                s.x *= scale;
                s.y *= scale;
                s.blur *= scale;
            }
        }
        if let Some(ext) = &mut i.ext {
            let e = Arc::make_mut(ext);
            for v in [&mut e.underline_offset, &mut e.letter_spacing_lp, &mut e.word_spacing_lp].into_iter().flatten() {
                z.length(v);
            }
        }
        let b = &mut self.box_style;
        z.size(&mut b.width);
        z.size(&mut b.height);
        z.edges(&mut b.border_width);
        for n in 0..4 {
            z.length(b.padding.side_mut(n));
            z.size(b.margin.side_mut(n));
        }
        if !PosGroup::is_initial(&b.pos) {
            let p = b.pos_mut();
            for n in 0..4 { z.size(p.inset.side_mut(n)); }
        }
        if !SizeLimits::is_initial(&b.limits) {
            let l = b.limits_mut();
            for v in [&mut l.min_width, &mut l.max_width, &mut l.min_height, &mut l.max_height, &mut l.flex_basis] {
                z.size(v);
            }
            z.length(&mut l.row_gap);
            z.length(&mut l.column_gap);
        }
        if !MiscGroup::is_initial(&b.misc) {
            let m = b.misc_mut();
            if let VerticalAlign::Length(v) = &mut m.vertical_align { *v *= scale; }
            z.length(&mut m.object_position.x);
            z.length(&mut m.object_position.y);
        }
        if !GridGroup::is_initial(&b.grid) {
            let g = b.grid_mut();
            for entry in g.grid_template_columns.iter_mut().chain(&mut g.grid_template_rows) {
                match entry {
                    TrackEntry::Size(t) => z.track(t),
                    TrackEntry::Repeat(_, list) => list.iter_mut().for_each(|t| z.track(t)),
                    TrackEntry::LineNames(_) => {}
                }
            }
            for t in g.grid_auto_columns.iter_mut().chain(&mut g.grid_auto_rows) { z.track(t); }
        }
        if !EffectsGroup::is_initial(&b.fx) { z.effects(b.fx_mut()); }
        if !PaintGroup::is_initial(&b.paint) {
            let p = b.paint_mut();
            z.edges(&mut p.border_width_computed);
            for r in &mut p.border_radius { z.length(r); }
            p.outline_width *= scale;
            p.outline_width_computed *= scale;
            p.outline_offset *= scale;
            if let Some(v) = &mut p.text_decoration_thickness { z.length(v); }
            if let Some(v) = &mut p.text_underline_offset { *v *= scale; }
            for s in &mut p.box_shadow {
                s.offset_x *= scale;
                s.offset_y *= scale;
                s.blur *= scale;
                s.spread *= scale;
            }
            z.layers(&mut p.background_images, &mut p.background_pictures, p.background_sizes.set_values_mut(), p.background_positions.set_values_mut());
        }
        if let Some(s) = &mut b.first_letter { Arc::make_mut(s).zoom_for_layout(scale); }
        if let Some(e) = &mut b.ext {
            e.transform_origin_z *= scale;
            if let Some(p) = &mut e.perspective_origin { z.position(p); }
            if let Some(values) = &mut e.border_radius_v { for v in values { z.length(v); } }
            for v in e.bg_pos_x.iter_mut().chain(&mut e.bg_pos_y).flatten() { z.length(v); }
            if let Some(s) = &mut e.first_line { Arc::make_mut(s).zoom_for_layout(scale); }
            if let Some(pic) = &mut e.marker_picture {
                pic.natural.width *= scale;
                pic.natural.height *= scale;
            }
            // The initial column rule width is medium (3px) and is normally
            // elided, even when the style makes the rule visible.
            if e.extra(PropId::ColumnRuleStyle).is_some() && e.extra(PropId::ColumnRuleWidth).is_none() {
                e.set_extra(PropId::ColumnRuleWidth, Some("3px".into()));
            }
            for (id, value) in &mut e.extra_props {
                if matches!(id, PropId::Perspective | PropId::ColumnWidth | PropId::ColumnRuleWidth | PropId::BlockStepSize
                    | PropId::ContainIntrinsicWidth | PropId::ContainIntrinsicHeight | PropId::ColumnHeight
                    | PropId::ScrollMarginTop | PropId::ScrollMarginRight | PropId::ScrollMarginBottom | PropId::ScrollMarginLeft
                    | PropId::ScrollPaddingTop | PropId::ScrollPaddingRight | PropId::ScrollPaddingBottom | PropId::ScrollPaddingLeft) {
                    let (prefix, length) = value.strip_prefix("auto ").map_or(("", value.as_str()), |v| ("auto ", v));
                    if let Some(px) = length.strip_suffix("px").and_then(|v| v.parse::<f32>().ok()) {
                        *value = format!("{prefix}{}px", px * scale);
                    }
                }
            }
        }
    }
}

struct Zoom(f32);

impl Zoom {
    fn edges(&self, e: &mut EdgeSizes) {
        e.left *= self.0;
        e.top *= self.0;
        e.right *= self.0;
        e.bottom *= self.0;
    }

    fn length(&self, v: &mut LengthPercentage) {
        match v {
            LengthPercentage::Px(px) => *px *= self.0,
            LengthPercentage::Percent(_) => {}
            LengthPercentage::Calc(n) => {
                // Evaluate the expression against the unzoomed percentage
                // base, then zoom its result. Products may contain numbers.
                let mut expr = (**n).clone();
                self.local_base(&mut expr);
                *n = Arc::new(CalcNode::Scale(Box::new(expr), self.0));
            }
        }
    }

    fn local_base(&self, n: &mut CalcNode) {
        use CalcNode::*;
        match n {
            Value { percent, .. } => *percent /= self.0,
            Size | WithZeroPercent(_) => {}
            Sum(v) | Min(v) | Max(v) | Hypot(v) => v.iter_mut().for_each(|x| self.local_base(x)),
            Random { bounds, .. } => {
                self.local_base(&mut bounds.0);
                self.local_base(&mut bounds.1);
                if let Some(step) = &mut bounds.2 { self.local_base(step); }
            }
            Scale(a, _) | Abs(a) | Sign(a) => self.local_base(a),
            Mod(a, b) | Rem(a, b) | Round(_, a, b) | Math(_, a, b) => {
                self.local_base(a);
                self.local_base(b);
            }
            Product(v) => v.iter_mut().for_each(|(x, _)| self.local_base(x)),
        }
    }

    fn size(&self, v: &mut LengthOrAuto) {
        use LengthOrAuto::*;
        if let Length(l) | FitContent(Some(l)) | Stretch(Some(l)) = v { self.length(l); }
    }

    fn track(&self, t: &mut TrackSize) {
        let breadth = |b: &mut TrackBreadth| if let TrackBreadth::Length(l) = b { self.length(l); };
        match t {
            TrackSize::Single(b) => breadth(b),
            TrackSize::MinMax(a, b) => { breadth(a); breadth(b); }
            TrackSize::FitContent(l) => self.length(l),
        }
    }

    fn position(&self, pos: &mut BackgroundPosition) {
        self.length(&mut pos.x);
        self.length(&mut pos.y);
    }

    fn layers(&self, images: &mut [BackgroundImage], pictures: &mut [Option<BgPicture>],
        sizes: &mut [BackgroundSize], positions: &mut [BackgroundPosition]) {
        for p in pictures.iter_mut().flatten() {
            p.natural.width *= self.0;
            p.natural.height *= self.0;
        }
        for size in sizes {
            if let BackgroundSize::Explicit(x, y) = size { self.size(x); self.size(y); }
        }
        for pos in positions { self.position(pos); }
        for image in images {
            let BackgroundImage::Gradient(g) = image else { continue };
            match &mut g.shape {
                GradientShape::Conic { center, .. } => self.position(center),
                GradientShape::Radial { center, extent, .. } => {
                    self.position(center);
                    match extent {
                        RadialExtent::Circle(r) => *r *= self.0,
                        RadialExtent::Ellipse(x, y) => { self.length(x); self.length(y); }
                        _ => {}
                    }
                }
                _ => {}
            }
            for stop in &mut g.stops {
                if let Some(v) = &mut stop.pos { self.length(v); }
                if let Some(v) = &mut stop.hint { self.length(v); }
            }
        }
    }

    fn effects(&self, f: &mut EffectsGroup) {
        let z = self.0;
        if let Some((x, y, depth)) = &mut f.translate {
            self.length(x);
            self.length(y);
            *depth *= z;
        }
        self.length(&mut f.transform_origin.x);
        self.length(&mut f.transform_origin.y);
        for op in &mut f.transform {
            match op {
                TransformOp::Translate(x, y) => { self.length(x); self.length(y); }
                TransformOp::TranslateZ(v) => *v *= z,
                TransformOp::Matrix(m) => { m[4] *= z; m[5] *= z; }
                TransformOp::Matrix3d(m) => {
                    // Conjugation by the zoom matrix scales translations
                    // and inversely scales the perspective row.
                    for k in 0..3 {
                        m[12 + k] *= z;
                        m[4 * k + 3] /= z;
                    }
                }
                _ => {}
            }
        }
        for filter in f.filter.iter_mut().chain(&mut f.backdrop_filter) {
            match filter {
                Filter::Blur(v) => *v *= z,
                Filter::DropShadow { x, y, blur, .. } => { *x *= z; *y *= z; *blur *= z; }
                _ => {}
            }
        }
        if let Some(clip) = &mut f.clip { for v in clip.iter_mut().flatten() { *v *= z; } }
        let radius = |r: &mut ShapeRadius| if let ShapeRadius::Length(v) = r { self.length(v); };
        match &mut f.clip_path {
            ClipPath::None => {}
            ClipPath::Inset { edges, radii } => {
                for n in 0..4 { self.length(edges.side_mut(n)); }
                for v in radii { self.length(v); }
            }
            ClipPath::Circle { r, at } => { radius(r); self.position(at); }
            ClipPath::Ellipse { rx, ry, at } => { radius(rx); radius(ry); self.position(at); }
            ClipPath::Polygon { points, .. } => {
                for (x, y) in points { self.length(x); self.length(y); }
            }
        }
        if let Some(mask) = &mut f.mask {
            let m = Arc::make_mut(mask);
            self.layers(&mut m.images, &mut m.pictures, &mut m.sizes, &mut m.positions);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{parse_inline_style, serialize_computed_property, StyleEngine, TransformOp};
    use crate::ua::tests::{El, read};
    use makepad_web_types::{Rect, Size};

    #[test]
    fn zoom_preserves_css_pixels_and_percentages() {
        let engine = StyleEngine::new();
        let style = |s: &str, parent| engine.compute_style(El("div"), parent, &parse_inline_style(s), Default::default());
        let parent = style("zoom: 150%; font: 10px/12px serif", None);
        let ink = style("-webkit-text-stroke-width: .5em; -webkit-text-stroke-color: red; text-rendering: optimizeLegibility", Some(&parent));
        let inherited = style("font-size: 15px; -webkit-text-stroke-width: -1px", Some(&ink));
        assert_eq!(read(&inherited, "-webkit-text-stroke-width"), "5px");
        assert_eq!(read(&inherited, "-webkit-text-stroke-color"), "rgb(255, 0, 0)");
        assert_eq!(read(&inherited, "text-rendering"), "optimizelegibility");
        let child = style("zoom: 2; width: calc(50% + 5px); padding: 2px; margin: 3px; border: 1px solid;
            position: relative; left: 10%; transform: matrix(1,0,0,1,7,9); box-shadow: 1px 2px 3px black", Some(&parent));
        assert_eq!(child.inherited.effective_zoom(), 3.0);
        let entry = crate::ContainerEntry::new(&child, Some(Size::new(300., 150.)), None);
        assert_eq!(entry.size, Some(Size::new(100., 50.)));
        let mut used = child.clone();
        used.zoom_for_layout(3.0);
        let b = &used.box_style;
        assert_eq!(b.width.resolve(300.), Some(165.));
        assert_eq!(b.padding.left.resolve(300.), 6.);
        assert_eq!(b.margin.left.resolve(300.), Some(9.));
        assert_eq!(b.border_width.left, 3.);
        assert_eq!(b.pos.inset.left.resolve(300.), Some(30.));
        assert_eq!(b.fx.transform, [TransformOp::Matrix([1., 0., 0., 1., 21., 27.])]);
        assert_eq!(b.paint.box_shadow[0].blur, 9.);
        assert_eq!(read(&child, "zoom"), "2");
        assert_eq!(read(&child, "font-size"), "10px");
        let rect = Some(Rect::new(0., 0., 165., 36.));
        assert_eq!(serialize_computed_property(&child, rect, rect, Size::new(300., 200.), "width"), "55px");
        assert_eq!(style("", Some(&child)).inherited.effective_zoom(), 3.);
        let mut columns = style("column-count: 2; column-rule-style: solid; scroll-margin: 5px; scroll-padding: 10% 12px", None);
        columns.zoom_for_layout(2.);
        assert_eq!(columns.multicol().unwrap().rule_width, 6.);
        let ext = columns.box_style.ext.as_ref().unwrap();
        assert_eq!(ext.extra(crate::PropId::ScrollMarginLeft), Some("10px"));
        assert_eq!(ext.extra(crate::PropId::ScrollPaddingTop), Some("10%"));
        assert_eq!(ext.extra(crate::PropId::ScrollPaddingRight), Some("24px"));
    }
}
