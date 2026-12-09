#![forbid(unsafe_code)]
//! Keep an embedding document's SVG filters outside a cross-origin document's paint.

use makepad_web_types::DisplayItem;
use std::ops::Range;

enum Scope {
    Open(DisplayItem),
    Close,
    Item,
}

fn scope(item: &DisplayItem) -> Scope {
    use DisplayItem::*;
    match item {
        PushClip { .. } | PushClipShape(_) | PushSvgClipPath { .. } => Scope::Open(PopClip),
        PushSvgFilter { .. } | PushFilter { .. } => Scope::Open(PopFilter),
        PushMask { .. } | PushSvgMask { .. } => Scope::Open(PopMask),
        PushOpacity(_) => Scope::Open(PopOpacity),
        PushTransform(_) => Scope::Open(PopTransform),
        PushTransform3D { .. } => Scope::Open(PopTransform3D),
        PushGroup { .. } => Scope::Open(PopGroup),
        PushScene3D => Scope::Open(PopScene3D),
        BeginPlane3D { .. } => Scope::Open(EndPlane3D),
        PushScroll { .. } => Scope::Open(PopScroll),
        PopClip | PopFilter | PopMask | PopOpacity | PopTransform | PopTransform3D | PopGroup
        | PopScene3D | EndPlane3D | PopScroll => Scope::Close,
        BackdropFilter { .. } | MaskSource { .. } | SetImageRendering { .. } | FillRect { .. }
        | FillGradient { .. } | FillImage { .. } | BoxShadow { .. } | Border { .. } | TextRun { .. }
        | DrawImage { .. } | DrawSvg { .. } | DrawCanvas { .. } | DrawVideo { .. } | FormControl { .. } => Scope::Item,
    }
}

struct OpenScope {
    push: DisplayItem,
    pop: DisplayItem,
}

impl OpenScope {
    fn svg_filter(&self) -> bool { matches!(self.push, DisplayItem::PushSvgFilter { .. }) }
}

/// Re-emit a list around sorted, non-overlapping cross-origin frame ranges. Each range
/// contains balanced child content. The returned spans locate it inside the rewritten list.
pub(crate) fn isolate_cross_origin_mapped(items: Vec<DisplayItem>, ranges: &[Range<usize>])
    -> (Vec<DisplayItem>, Vec<Range<usize>>) {
    if ranges.is_empty() { return (items, Vec::new()); }
    if !items.iter().any(|i| matches!(i, DisplayItem::PushSvgFilter { .. })) {
        return (items, ranges.to_vec());
    }
    let mut out = Vec::with_capacity(items.len());
    let mut remapped = Vec::with_capacity(ranges.len());
    let mut stack = Vec::<OpenScope>::new();
    let mut iter = items.into_iter();
    let mut at = 0;
    for r in ranges {
        for item in iter.by_ref().take(r.start - at) {
            match scope(&item) {
                Scope::Open(pop) => stack.push(OpenScope { push: item.clone(), pop }),
                Scope::Close => { stack.pop(); }
                Scope::Item => {}
            }
            out.push(item);
        }
        let split = stack.iter().position(OpenScope::svg_filter)
            .map(|k| &stack[k..])
            .filter(|s| !r.is_empty() && !s.iter().any(|e| matches!(e.pop, DisplayItem::PopMask)))
            .unwrap_or_default();
        out.extend(split.iter().rev().map(|e| e.pop.clone()));
        out.extend(split.iter().filter(|e| !e.svg_filter()).map(|e| e.push.clone()));
        let start = out.len();
        out.extend(iter.by_ref().take(r.len()));
        remapped.push(start..out.len());
        out.extend(split.iter().rev().filter(|e| !e.svg_filter()).map(|e| e.pop.clone()));
        out.extend(split.iter().map(|e| e.push.clone()));
        at = r.end;
    }
    out.extend(iter);
    (out, remapped)
}

pub(crate) fn isolate_cross_origin(items: Vec<DisplayItem>, ranges: &[Range<usize>]) -> Vec<DisplayItem> {
    isolate_cross_origin_mapped(items, ranges).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_types::{BorderRadii, Color, Rect, SvgHandle};

    #[test]
    fn svg_filter_skips_cross_origin_range() {
        use DisplayItem::*;
        let rect = Rect::new(0., 0., 10., 10.);
        let svg = PushSvgFilter { bounds: rect, bbox: rect, svg: SvgHandle::DOC_DEFS,
            filter: "url(#f)".into(), current_color: Color::BLACK };
        let draw = |v| FillRect { rect, color: Color::rgb(v, 0, 0), radii: BorderRadii::ZERO };
        let (a, b, c) = (draw(1), draw(2), draw(3));
        let before = vec![svg.clone(), PushOpacity(0.5), a.clone(), b.clone(), c.clone(), PopOpacity, PopFilter];
        let ptr = before.as_ptr();
        let same = isolate_cross_origin(before, &[]);
        assert_eq!(ptr, same.as_ptr());
        let (after, spans) = isolate_cross_origin_mapped(same, &[3..4]);
        assert_eq!(after, [svg.clone(), PushOpacity(0.5), a, PopOpacity, PopFilter, PushOpacity(0.5),
            b.clone(), PopOpacity, svg.clone(), PushOpacity(0.5), c, PopOpacity, PopFilter]);
        assert_eq!(spans, [6..7]);
        assert_eq!(after[spans[0].clone()], [b.clone()]);
        for list in [
            vec![PushFilter { bounds: rect, ops: vec![] }, PushOpacity(0.5), b.clone(), PopOpacity, PopFilter],
            vec![svg, PushMask { bounds: rect }, b, PopMask, PopFilter],
        ] {
            let (after, spans) = isolate_cross_origin_mapped(list.clone(), &[2..3]);
            assert_eq!(after, list);
            assert_eq!(spans, [2..3]);
        }
    }
}
