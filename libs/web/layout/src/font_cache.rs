//! Per-layout interning of `FontSpec`s, so inline segments and text fragments share one
//! copy of each distinct font instead of cloning it per box, per segment and per fragment.
//! The family list is shared with the computed style it came from.

use makepad_web_css::ComputedStyle;
use makepad_web_types::text::FontFamilies;
use makepad_web_types::FontSpec;
use makepad_web_css::FastMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// The fonts of one layout pass, by id. Ids index [`crate::PaintableTree::font_table`].
#[derive(Default)]
pub(crate) struct FontSpecCache {
    table: Vec<Arc<FontSpec>>,
    // Replay even fonts used only by intrinsic probes, in first-use order.
    pub record: bool,
    pub trace: Vec<u32>,
    /// Content hash to the ids that share it; a lookup hashes and compares in place.
    by_hash: FastMap<u64, Vec<u32>>,
}

/// The numeric fields of a `FontSpec`, compared by bits so interning never merges two
/// specs whose values differ (`0.0` / `-0.0` included).
type FontNums = (u32, u16, bool, u32, u32);

fn nums(f: &FontSpec) -> FontNums {
    (f.size_px.to_bits(), f.weight, f.italic, f.letter_spacing.to_bits(), f.word_spacing.to_bits())
}

impl FontSpecCache {
    /// The id of the font with these fields, interning it on first sight.
    pub(crate) fn intern_parts(&mut self, families: &FontFamilies, size_px: f32, weight: u16, italic: bool,
                               letter_spacing: f32, word_spacing: f32) -> u32 {
        let key = (size_px.to_bits(), weight, italic, letter_spacing.to_bits(), word_spacing.to_bits());
        let mut h = std::collections::hash_map::DefaultHasher::new();
        families.hash(&mut h);
        key.hash(&mut h);
        let ids = self.by_hash.entry(h.finish()).or_default();
        if let Some(&id) = ids.iter().find(|&&id| {
            let f = &self.table[id as usize];
            nums(f) == key && f.families == *families
        }) {
            if self.record { self.trace.push(id); }
            return id;
        }
        let id = self.table.len() as u32;
        self.table.push(Arc::new(FontSpec {
            families: Arc::clone(families),
            size_px,
            weight,
            italic,
            letter_spacing,
            word_spacing,
        }));
        ids.push(id);
        if self.record { self.trace.push(id); }
        id
    }

    pub(crate) fn intern(&mut self, f: &FontSpec) -> u32 {
        self.intern_parts(&f.families, f.size_px, f.weight, f.italic, f.letter_spacing, f.word_spacing)
    }

    /// The used font of `style`'s text: its inherited font with `letter-spacing` and
    /// `word-spacing` lengths resolved against the font size.
    pub(crate) fn intern_style(&mut self, style: &ComputedStyle) -> u32 {
        let inh = &style.inherited;
        let (mut ls, mut ws) = (inh.letter_spacing, inh.word_spacing);
        if let Some(ext) = inh.ext.as_deref() {
            if let Some(lp) = &ext.letter_spacing_lp {
                ls = lp.resolve(inh.font_size);
            }
            if let Some(lp) = &ext.word_spacing_lp {
                ws = lp.resolve(inh.font_size);
            }
        }
        self.intern_parts(&inh.font_family, inh.used_font_size(), inh.font_weight, inh.font_italic, ls, ws)
    }

    pub(crate) fn get(&self, id: u32) -> &FontSpec {
        &self.table[id as usize]
    }

    pub(crate) fn arc(&self, id: u32) -> Arc<FontSpec> {
        self.table[id as usize].clone()
    }

    /// The interned fonts in id order, for the finished `PaintableTree`.
    pub(crate) fn into_table(self) -> Vec<FontSpec> {
        self.table.into_iter().map(Arc::unwrap_or_clone).collect()
    }
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_css::{BoxStyle, ComputedStyle, Display};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    fn style(display: Display, size: f32, families: &[&str], weight: u16, italic: bool, letter_spacing: f32) -> ComputedStyle {
        let mut s = ComputedStyle { box_style: BoxStyle { display, ..Default::default() }, ..Default::default() };
        let inh = Arc::make_mut(&mut s.inherited);
        inh.font_family = makepad_web_types::FontSpec::families_from_strs(families);
        (inh.font_size, inh.font_weight, inh.font_italic, inh.letter_spacing) = (size, weight, italic, letter_spacing);
        s
    }

    #[test]
    fn font_table_interning_matches_cloned_font_specs() {
        let span = |id: u32, s: ComputedStyle, text: &str| LayoutInputNode::element(id, "span", s, vec![LayoutInputNode::text(id + 1, text)]);
        let big = || style(Display::Inline, 20.0, &["sans-serif", "x"], 400, true, 0.0);
        let para = |id: u32| LayoutInputNode::element(id, "p", style(Display::Block, 10.0, &["serif"], 400, false, 0.0), vec![
            LayoutInputNode::text(id + 1, "plain words "),
            span(id + 2, big(), "big italic "),
            span(id + 4, style(Display::Inline, 10.0, &["serif"], 700, false, 0.0), "bold "),
            span(id + 6, style(Display::Inline, 10.0, &["serif"], 400, false, 1.5), "spaced "),
            span(id + 8, big(), "big again"),
        ]);
        let root = LayoutInputNode::element(1, "div", style(Display::Block, 10.0, &["serif"], 400, false, 0.0), vec![para(10), para(30)]);
        let tree = compute_layout(&root, Size::new(120.0, 400.0), &mut FixedTextMeasurer);

        let mut runs = 0;
        let mut id_of = Vec::new();
        for item in tree.nodes.iter().flat_map(|n| n.lines.iter().flat_map(|l| &l.items)) {
            let LineItem::Text(t) = item else { continue };
            let expected = tree.nodes[t.owner].style.inherited.font();
            assert_eq!(tree.fragment_font(t), &expected, "fragment {:?} reads its owner's font", t.text);
            id_of.push((expected, t.font_id));
            runs += 1;
        }
        assert!(runs >= 10, "two wrapped paragraphs of five styled runs: {runs}");
        for (a, ida) in &id_of {
            for (b, idb) in &id_of {
                assert_eq!(a == b, ida == idb, "equal fonts share one id, distinct fonts never do");
            }
        }
        for (i, a) in tree.font_table.iter().enumerate() {
            assert!(tree.font_table[i + 1..].iter().all(|b| b != a), "each font is interned once: {a:?}");
        }
    }
}
