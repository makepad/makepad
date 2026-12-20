//! Boxes that anchors place (CSS Anchor Positioning 1), as the passes outside layout see them:
//! which boxes those are, and the values script reads of them.
#![forbid(unsafe_code)]

use makepad_web_css::{ComputedStyle, LengthOrAuto, PropId};
use makepad_web_layout::{AnchorReads, PaintNode};

fn extra(style: &ComputedStyle, id: PropId) -> Option<&str> {
    style.box_style.ext.as_ref()?.extra(id).filter(|v| *v != "none")
}

/// Whether anchors, or the room around one, can place the box of `style`.
pub(crate) fn reads_anchors(style: &ComputedStyle) -> bool {
    style.is_out_of_flow() && style.box_style.ext.as_ref().is_some_and(|e| {
        e.anchor.as_ref().is_some_and(|a| !a.values.is_empty() || !a.tries.is_empty())
            || extra(style, PropId::PositionAnchor).is_some_and(|name| name.starts_with("--"))
            || extra(style, PropId::PositionArea).is_some() || extra(style, PropId::PositionTryFallbacks).is_some()
    })
}

/// Whether `style` makes its box an anchor or limits where the anchors below it are found.
pub(crate) fn names_anchor(style: &ComputedStyle) -> bool {
    extra(style, PropId::AnchorName).is_some() || extra(style, PropId::AnchorScope).is_some()
}

/// Gives `style` the insets, margins and sizes its laid-out box `l` took: those of the position
/// option layout chose (§5.1), with the anchor functions resolved (§3). Cost: O(1), and nothing
/// for a box that reads no anchors.
pub(crate) fn take_chosen(style: &mut ComputedStyle, l: &PaintNode) {
    if !reads_anchors(style) {
        return;
    }
    let (to, from) = (&mut style.box_style, &l.style.box_style);
    to.pos = from.pos.clone();
    to.margin = from.margin.clone();
    to.width = from.width.clone();
    to.height = from.height.clone();
    to.limits = from.limits.clone();
    to.align_self = from.align_self;
}

/// Makes the `auto` insets and margins of an anchored box zero along the axes that
/// `position-area` or `anchor-center` aligns, as layout uses them (§3.1, §4.1).
pub(crate) fn zero_aligned_autos(style: &mut ComputedStyle, l: &PaintNode) {
    let Some(anchor) = l.anchor_scroll().filter(|_| style.is_out_of_flow()) else { return };
    let area = extra(style, PropId::PositionArea).is_some();
    for (reads, sides) in anchor.reads.into_iter().zip([[3, 1], [0, 2]]) {
        let inset = &style.box_style.pos.inset;
        // Both edges follow the anchor with neither inset set: the chosen option is an area.
        let aligned = match reads {
            AnchorReads::Center => true,
            AnchorReads::Edge => area || sides.iter().all(|&s| inset.side(s).is_auto()),
            AnchorReads::No => false,
        };
        for s in sides.into_iter().filter(|_| aligned) {
            if style.box_style.pos.inset.side(s).is_auto() {
                *style.box_style.pos_mut().inset.side_mut(s) = LengthOrAuto::px(0.0);
            }
            if style.box_style.margin.side(s).is_auto() {
                *style.box_style.margin.side_mut(s) = LengthOrAuto::px(0.0);
            }
        }
    }
}
