//! `position-visibility` for anchored boxes (CSS Anchor Positioning 1 §6).
//! Layout moves an anchored box with its scrolled anchor; here it goes unpainted.

use crate::effects::sticky_offset;
use crate::painter_box::clips_contents;
use makepad_web_css::{PropId, Visibility};
use makepad_web_layout::{PaintNode, PaintableTree};
use makepad_web_types::Point;

fn ext(n: &PaintNode, id: PropId) -> Option<&str> {
    n.style.box_style.ext.as_ref()?.extra(id)
}

/// Whether the box's paint depends on where its anchor has scrolled.
pub(crate) fn is_anchored(n: &PaintNode) -> bool {
    n.anchor_scroll().is_some()
}

/// Whether the boxes between the anchor and box `of` still show any of it.
fn shows(tree: &PaintableTree, anchor: usize, of: usize) -> bool {
    let mut visible = tree.nodes[anchor].style.inherited.visibility == Visibility::Visible;
    tree.anchor_follow(anchor, of, |n, rect| {
        if clips_contents(&n.style.box_style) {
            let port = n.padding_box;
            visible &= rect.x < port.right() && port.x < rect.right() && rect.y < port.bottom() && port.y < rect.bottom();
        }
    });
    visible
}

/// Whether `position-visibility` hides box `index` for what has scrolled since layout.
/// Layout has judged the anchor's visibility; scroll containers are judged here.
fn hidden_self(tree: &PaintableTree, index: usize) -> bool {
    let (Some(anchor), Some(cb)) = (tree.default_anchor(index), tree.nodes[index].parent) else { return false };
    let conditions = ext(&tree.nodes[index], PropId::PositionVisibility).unwrap_or("anchor-visible");
    let has = |c| conditions.split_ascii_whitespace().any(|w| w == c);
    // An anchor that is itself hidden this way is not visible either; an anchor
    // comes before the boxes placed against it, which ends the chain.
    if has("anchor-visible") && (!shows(tree, anchor, index) || anchor < index && hidden(tree, anchor)) {
        return true;
    }
    if has("no-overflow") {
        if let Some(fits) = tree.nodes[index].anchor_fits() { return !fits; }
        let by = sticky_offset(tree, index);
        if by != Point::ZERO {
            let (b, within) = (tree.nodes[index].border_box, tree.nodes[cb].padding_box);
            let (x, y) = (b.x + by.x, b.y + by.y);
            return x < within.x || y < within.y || x + b.width > within.right() || y + b.height > within.bottom();
        }
    }
    false
}

/// Whether box `index` goes unpainted: it, or a box it is in, is hidden.
pub(crate) fn hidden(tree: &PaintableTree, index: usize) -> bool {
    std::iter::successors(Some(index), |&i| tree.nodes[i].parent).any(|i| hidden_self(tree, i))
}
