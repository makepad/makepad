#![forbid(unsafe_code)]
//! Keep an embedding document's SVG filters outside a cross-origin document's paint.

use makepad_web_types::DisplayItem;
use std::ops::Range;
use std::collections::HashMap;

enum Scope {
    Open(DisplayItem),
    Close,
    Item,
}

fn scope(item: &DisplayItem) -> Scope {
    use DisplayItem::*;
    match item {
        PushClip { .. } | PushClipShape(_) | PushSvgClipPath(_) => Scope::Open(PopClip),
        PushSvgFilter(_) | PushFilter(_) => Scope::Open(PopFilter),
        PushMask { .. } | PushSvgMask(_) => Scope::Open(PopMask),
        PushOpacity(_) => Scope::Open(PopOpacity),
        PushTransform(_) => Scope::Open(PopTransform),
        PushTransform3D(_) => Scope::Open(PopTransform3D),
        PushGroup { .. } => Scope::Open(PopGroup),
        PushScene3D => Scope::Open(PopScene3D),
        BeginPlane3D(_) => Scope::Open(EndPlane3D),
        PushScroll { .. } => Scope::Open(PopScroll),
        PopClip | PopFilter | PopMask | PopOpacity | PopTransform | PopTransform3D | PopGroup
        | PopScene3D | EndPlane3D | PopScroll => Scope::Close,
        BackdropFilter(_) | MaskSource { .. } | SetImageRendering { .. } | FillRect { .. }
        | FillGradient(_) | FillImage(_) | BoxShadow(_) | Border(_) | TextRun { .. }
        | SurfaceHitRegion { .. } | EmbedSurface { .. } | DrawImage { .. } | DrawSvg { .. } | DrawCanvas { .. } | DrawVideo { .. } | FormControl(_) => Scope::Item,
    }
}

struct OpenScope {
    push: DisplayItem,
    pop: DisplayItem,
    mask_source: Vec<DisplayItem>,
}

impl OpenScope {
    fn close(&self, out: &mut Vec<DisplayItem>) {
        out.extend_from_slice(&self.mask_source);
        out.push(self.pop.clone());
    }

    fn svg_filter(&self) -> bool { matches!(self.push, DisplayItem::PushSvgFilter(_)) }
}

/// A mask interrupted in its content half needs its original mask image each time
/// the group closes. SVG masks carry their source in the opening item already.
fn interrupted_masks(items: &[DisplayItem], ranges: &[Range<usize>]) -> HashMap<usize, Vec<DisplayItem>> {
    let mut groups = Vec::new();
    let mut sources = HashMap::new();
    for (i,item) in items.iter().enumerate() {
        match item {
            DisplayItem::PushMask { .. } | DisplayItem::PushSvgMask(_) => groups.push((i,None)),
            DisplayItem::MaskSource { .. } => if let Some((_,source)) = groups.last_mut() { *source = Some(i); },
            DisplayItem::PopMask => if let Some((open,Some(source))) = groups.pop() {
                let first = ranges.partition_point(|r| r.start <= open);
                if ranges.get(first).is_some_and(|r| r.end <= source) {
                    sources.insert(open, items[source..i].to_vec());
                }
            },
            _ => {}
        }
    }
    sources
}

/// Re-emit a list around sorted, non-overlapping cross-origin frame ranges. Each range
/// contains balanced child content. The returned spans locate it inside the rewritten list.
pub(crate) fn isolate_cross_origin_mapped(items: Vec<DisplayItem>, ranges: &[Range<usize>])
    -> (Vec<DisplayItem>, Vec<Range<usize>>) {
    if ranges.is_empty() { return (items, Vec::new()); }
    if !items.iter().any(|i| matches!(i, DisplayItem::PushSvgFilter(_))) {
        return (items, ranges.to_vec());
    }
    let mut out = Vec::with_capacity(items.len());
    let mut remapped = Vec::with_capacity(ranges.len());
    let mut stack = Vec::<OpenScope>::new();
    let mut masks = interrupted_masks(&items, ranges);
    let mut iter = items.into_iter().enumerate();
    let mut at = 0;
    for r in ranges {
        for (i,item) in iter.by_ref().take(r.start - at) {
            match scope(&item) {
                Scope::Open(pop) => stack.push(OpenScope { push: item.clone(), pop, mask_source: masks.remove(&i).unwrap_or_default() }),
                Scope::Close => { stack.pop(); }
                Scope::Item => {}
            }
            out.push(item);
        }
        let split = stack.iter().position(OpenScope::svg_filter)
            .map(|k| &stack[k..])
            .filter(|_| !r.is_empty())
            .unwrap_or_default();
        for e in split.iter().rev() { e.close(&mut out); }
        out.extend(split.iter().filter(|e| !e.svg_filter()).map(|e| e.push.clone()));
        let start = out.len();
        out.extend(iter.by_ref().take(r.len()).map(|(_,i)| i));
        remapped.push(start..out.len());
        for e in split.iter().rev().filter(|e| !e.svg_filter()) { e.close(&mut out); }
        out.extend(split.iter().map(|e| e.push.clone()));
        at = r.end;
    }
    out.extend(iter.map(|(_,i)| i));
    (out, remapped)
}

pub(crate) fn isolate_cross_origin(items: Vec<DisplayItem>, ranges: &[Range<usize>]) -> Vec<DisplayItem> {
    isolate_cross_origin_mapped(items, ranges).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_types::{BorderRadii, Color, PushFilterData, Rect, SvgFilterData, SvgHandle};

    #[test]
    fn svg_filter_skips_cross_origin_range() {
        use DisplayItem::*;
        let rect = Rect::new(0., 0., 10., 10.);
        let svg = DisplayItem::from(SvgFilterData { bounds: rect, bbox: rect, svg: SvgHandle::DOC_DEFS,
            filter: "url(#f)".into(), current_color: Color::BLACK });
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
        let list = vec![DisplayItem::from(PushFilterData { bounds: rect, ops: vec![] }), PushOpacity(0.5), b.clone(), PopOpacity, PopFilter];
        let (after, spans) = isolate_cross_origin_mapped(list.clone(), &[2..3]);
        assert_eq!(after, list);
        assert_eq!(spans, [2..3]);

        let mask = PushMask { bounds: rect };
        let source = MaskSource { luminance: false };
        let input = vec![svg.clone(),mask.clone(),b.clone(),source.clone(),draw(9),PopMask,PopFilter];
        let (after, spans) = isolate_cross_origin_mapped(input, &[2..3]);
        assert_eq!(after, [svg.clone(),mask.clone(),source.clone(),draw(9),PopMask,PopFilter,
            mask.clone(),b.clone(),source.clone(),draw(9),PopMask,svg,mask,source,draw(9),PopMask,PopFilter]);
        assert_eq!(after[spans[0].clone()], [b]);
    }
}
