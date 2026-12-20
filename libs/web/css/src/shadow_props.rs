#![forbid(unsafe_code)]
//! CSS Borders 4 shadow component lists and border clipping lengths.

use crate::cssom_serialize::{color, lp_computed, num, px};
use crate::cssom_specified::ser_lp;
use crate::props_ext::{color_or_current, length, one_of, same, Comps, Def, Val};
use crate::shorthand::Builder;
use crate::values::{split_commas, split_components, ColorCtx, LengthCtx};
use crate::{tokenize, BoxShadow, BoxStyle, PropId as P, Token};

pub(crate) static DEFS: &[Def] = &[
    Def::new(P::BoxShadowColor, "currentcolor", |c, ctx| list(c, ctx, P::BoxShadowColor)),
    Def::new(P::BoxShadowOffset, "none", |c, ctx| list(c, ctx, P::BoxShadowOffset)),
    Def::new(P::BoxShadowBlur, "0px", |c, ctx| list(c, ctx, P::BoxShadowBlur)),
    Def::new(P::BoxShadowSpread, "0px", |c, ctx| list(c, ctx, P::BoxShadowSpread)),
    Def::new(P::BoxShadowPosition, "outset", |c, ctx| list(c, ctx, P::BoxShadowPosition)),
    Def::new(P::BorderClip, "normal", border_clip),
];

fn border_clip(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(s) = one_of(c, &["normal"]) { return same(s); }
    let mut spec = Vec::new();
    let mut comp = Vec::new();
    for t in c {
        if crate::values::negative_literal(t) {
            return None;
        }
        let css = if matches!(t, [Token::Number { value: 0., .. }]) { "0".into() } else { ser_lp(t)? };
        let computed = if let Some(f) = crate::calc::parse_flex(t, ctx) {
            format!("{}fr", num(f.max(0.)))
        } else if css == "0" {
            css.clone()
        } else {
            lp_computed(&crate::cascade::non_negative(crate::calc::parse_length_percentage(t, ctx)?))
        };
        spec.push(css);
        comp.push(computed);
    }
    (!spec.is_empty()).then(|| Val { spec: spec.join(" "), comp: comp.join(" ") })
}

fn list(c: &Comps<'_>, ctx: &LengthCtx, id: P) -> Option<Val> {
    let mut spec = Vec::new();
    let mut comp = Vec::new();
    for layer in c.split(|t| matches!(t, [Token::Comma])) {
        if id == P::BoxShadowColor {
            let v = color_or_current(layer, ctx)?;
            spec.push(v.spec);
            comp.push(v.comp);
        } else if id == P::BoxShadowPosition {
            let w = one_of(layer, &["inset", "outset"])?;
            spec.push(w.clone());
            comp.push(w);
        } else if id == P::BoxShadowOffset && one_of(layer, &["none"]).is_some() {
            spec.push("none".into());
            comp.push("none".into());
        } else {
            if layer.len() != 1 && !(id == P::BoxShadowOffset && layer.len() == 2) { return None; }
            let mut specified = Vec::new();
            let mut computed = Vec::new();
            for t in layer {
                let (s, n) = length(t, ctx, (id == P::BoxShadowBlur).then_some(0.))?;
                specified.push(if matches!(t, [Token::Number { .. }]) { "0".into() } else { s });
                computed.push(px(n));
            }
            spec.push(specified.join(" "));
            computed.dedup();
            comp.push(computed.join(" "));
        }
    }
    Some(Val { spec: spec.join(", "), comp: comp.join(", ") })
}

pub(crate) const COMPONENTS: [P; 5] = [P::BoxShadowOffset, P::BoxShadowBlur, P::BoxShadowSpread, P::BoxShadowPosition, P::BoxShadowColor];

/// Read a component from the painted layers when the shorthand set it.
pub(crate) fn component(b: &BoxStyle, id: P) -> Option<String> {
    if let Some(s) = b.ext.as_ref().and_then(|e| e.extra(id)) { return Some(s.to_owned()); }
    if b.paint.box_shadow.is_empty() { return None; }
    Some(b.paint.box_shadow.iter().map(|s| match id {
        P::BoxShadowOffset if s.offset_x == s.offset_y => px(s.offset_x),
        P::BoxShadowOffset => format!("{} {}", px(s.offset_x), px(s.offset_y)),
        P::BoxShadowBlur => px(s.blur),
        P::BoxShadowSpread => px(s.spread),
        P::BoxShadowPosition => if s.inset { "inset" } else { "outset" }.into(),
        _ => color(s.color),
    }).collect::<Vec<_>>().join(", "))
}

impl Builder<'_> {
    pub(crate) fn reset_shadow_components(&mut self, from: Option<&BoxStyle>) {
        if let Some(ext) = &mut self.bx.ext {
            ext.extra_props.retain(|(id, _)| !COMPONENTS.contains(id));
        }
        self.shadow_components = false;
        if let Some(ext) = from.and_then(|b| b.ext.as_ref()) {
            for (id, css) in ext.extra_props.iter().filter(|(id, _)| COMPONENTS.contains(id)) {
                self.set_shadow_component(*id, css.clone());
            }
        }
    }

    pub(crate) fn set_shadow_component(&mut self, id: P, css: String) {
        self.bx.ext.get_or_insert_with(Default::default).set_extra(id, Some(css));
        self.shadow_components = true;
    }

    /// The offset list determines the layer count. Shorter lists repeat.
    /// Keep the original lists for CSSOM even when some entries are unused.
    pub(crate) fn finish_shadow_components(&mut self) {
        let cc = ColorCtx { current: self.inherited.color, dark_mode: self.dark_mode };
        let lists = COMPONENTS.map(|id| {
            let css = component(&self.bx, id).unwrap_or_else(|| crate::props_ext::def(id).unwrap().initial.to_owned());
            tokenize(&css)
        });
        let [offsets, blur, spread, position, colors] = lists.each_ref().map(|v| split_commas(v));
        let mut shadows = Vec::new();
        for (i, offset) in offsets.iter().enumerate() {
            let xy = split_components(offset);
            if one_of(&xy, &["none"]).is_some() { continue; }
            let layer = |v: &Vec<&[Token]>| i % v.len();
            let dim = |v: &[Token]| crate::calc::parse_length(crate::shorthand::trim(v), &self.ctx).unwrap_or_default();
            let x = dim(xy[0]);
            shadows.push(BoxShadow {
                offset_x: x, offset_y: xy.get(1).map_or(x, |t| dim(t)),
                blur: dim(blur[layer(&blur)]), spread: dim(spread[layer(&spread)]),
                inset: crate::shorthand::ident_in(crate::shorthand::trim(position[layer(&position)]), &["inset"]),
                color: crate::color::parse_color_ctx(crate::shorthand::trim(colors[layer(&colors)]), cc).unwrap_or(cc.current),
            });
        }
        self.bx.paint_mut().box_shadow = shadows;
    }
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};

    #[test]
    fn component_lists_cascade_and_repeat_on_offsets() {
        let engine = crate::StyleEngine::new();
        let style = |s| engine.compute_style(El("div"), None, &crate::parse_inline_style(s), Default::default());
        let s = style("box-shadow: red 1px 2px; box-shadow-offset: 3px 3px, 2em 0; box-shadow-position: inset, outset; box-shadow-spread: -2px; box-shadow-blur: 1px; box-shadow-blur: -1px");
        assert_eq!(read(&s, "box-shadow-offset"), "3px, 32px 0px");
        let layers = &s.box_style.paint.box_shadow;
        assert_eq!(layers.len(), 2);
        assert!(layers[0].inset && !layers[1].inset);
        assert_eq!((layers[1].blur, layers[1].spread, layers[1].color.r), (1., -2., 255));
        assert_eq!(read(&style("box-shadow-color: red; box-shadow: blue 1px 1px"), "box-shadow-color"), "rgb(0, 0, 255)");
        assert_eq!(read(&style("border-clip: 1em 10% 1fr; border-clip: -1px"), "border-clip"), "16px 10% 1fr");
        assert!(crate::validate_declaration("box-shadow-offset", "1px,").is_none());
    }
}
