#![forbid(unsafe_code)]

//! Formatting the first formatted line of a block container.
use crate::bfc::Ctx;
use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use crate::ifc::{LineEnd, Lines, PieceKind};
use crate::inline_segs::{font_info, SegBuilder, SegKind, Segs};
use makepad_web_css::{ComputedStyle, PropId};
use makepad_web_types::{Color, TextDecoration};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(crate) fn effective_first_line_style(block: &BoxNode<'_>) -> Option<Arc<ComputedStyle>> {
    if !block.first_formatted_line
        || !matches!(
            block.kind,
            BoxKind::Block | BoxKind::TableCell { .. } | BoxKind::TableCaption | BoxKind::Fieldset
        )
    {
        return None;
    }
    block.style.box_style.ext.as_ref()?.first_line.clone()
}

pub(crate) fn apply_first_line_override(base: &ComputedStyle, fl: &ComputedStyle) -> ComputedStyle {
    inherit_from_line(base, base, fl)
}

fn inherit_from_line(base: &ComputedStyle, origin: &ComputedStyle, fl: &ComputedStyle) -> ComputedStyle {
    let mut result = base.clone();
    let dst = Arc::make_mut(&mut result.inherited);
    macro_rules! inherit {
        ($($field:ident),*) => { $(if dst.$field == origin.inherited.$field {
            dst.$field = fl.inherited.$field.clone();
        })* };
    }
    inherit!(
        font_family,
        font_size,
        font_weight,
        font_italic,
        color,
        line_height,
        letter_spacing,
        word_spacing,
        text_transform,
        text_shadow
    );
    let ext = |style: &ComputedStyle| style.inherited.ext.clone().unwrap_or_default();
    if fl.inherited.ext != origin.inherited.ext {
        let parent = ext(origin);
        let pseudo = ext(fl);
        let actual = Arc::make_mut(dst.ext.get_or_insert_with(Default::default));
        for id in [PropId::TextAutospace, PropId::TextAutospaceSize] {
            if actual.extra(id) == parent.extra(id) {
                actual.set_extra(id, pseudo.extra(id).map(str::to_owned));
            }
        }
        if actual.text_transform_css == parent.text_transform_css {
            actual.text_transform_css.clone_from(&pseudo.text_transform_css);
        }
        if actual.letter_spacing_lp == parent.letter_spacing_lp {
            actual.letter_spacing_lp = pseudo.letter_spacing_lp.clone();
        }
        if actual.word_spacing_lp == parent.word_spacing_lp {
            actual.word_spacing_lp = pseudo.word_spacing_lp.clone();
        }
    }
    result
}

pub(crate) struct Styles {
    pub(crate) pseudo: Arc<ComputedStyle>,
    inherited: HashMap<*const ComputedStyle, ComputedStyle>,
    /// The inline styles whose colour comes from the line: no element from theirs up to the
    /// block declares one.
    line_color: HashSet<*const ComputedStyle>,
}

impl Styles {
    pub(crate) fn new(block: &BoxNode<'_>, pseudo: Arc<ComputedStyle>) -> Self {
        let mut inherited = HashMap::new();
        inherited.insert(
            Arc::as_ptr(&block.style),
            apply_first_line_override(&block.style, &pseudo),
        );
        let mut line_color = HashSet::from([Arc::as_ptr(&block.style)]);
        let mut open = Vec::new();
        for item in &block.inline {
            if let InlineItem::Text { style, .. } | InlineItem::Open { style, .. } = item {
                inherited
                    .entry(Arc::as_ptr(style))
                    .or_insert_with(|| inherit_from_line(style, &block.style, &pseudo));
            }
            match item {
                InlineItem::Open { style, .. } => {
                    let takes = open.last().copied().unwrap_or(true) && style.box_style.inherits_color;
                    open.push(takes);
                    if takes {
                        line_color.insert(Arc::as_ptr(style));
                    }
                }
                InlineItem::Text { style, .. } if open.last().copied().unwrap_or(true) => {
                    line_color.insert(Arc::as_ptr(style));
                }
                InlineItem::Close => { open.pop(); }
                _ => {}
            }
        }
        Self { pseudo, inherited, line_color }
    }

    pub(crate) fn get(&self, style: &Arc<ComputedStyle>) -> &ComputedStyle {
        &self.inherited[&Arc::as_ptr(style)]
    }
}

/// A first-line break in the measured stream. For a soft wrap the last
/// included piece can end partway through its segment after emergency wrapping.
#[derive(Clone, Copy)]
pub(crate) struct Break {
    pub(crate) end: LineEnd,
    pub(crate) segment: usize,
    pub(crate) offset: usize,
    pub(crate) hyphenated: bool,
}

pub(crate) fn source_cut(segs: &Segs, split: Break) -> (usize, usize) {
    if split.end == LineEnd::Forced {
        let br = segs.segs.iter().find(|s| s.kind == SegKind::Break).unwrap();
        return if br.end > 0 {
            (br.item, br.end)
        } else {
            (br.item + 1, 0)
        };
    }
    let seg = &segs.segs[split.segment];
    if !matches!(seg.kind, SegKind::Word | SegKind::Space) {
        return (seg.item + 1, 0);
    }
    let offset = split.offset.min(seg.end);
    let marks = segs.source_marks.as_deref().unwrap();
    let i = marks.partition_point(|&(item, rendered, _)| (item, rendered) < (seg.item, offset));
    let i = if split.hyphenated {
        // A removed soft hyphen and the next source cluster share a rendered offset.
        // Include the discretionary character in the first-line prefix.
        marks
            .partition_point(|&(item, rendered, _)| (item, rendered) <= (seg.item, offset))
            .saturating_sub(1)
    } else {
        i
    };
    marks
        .get(i)
        .filter(|m| m.0 == seg.item)
        .map_or((seg.item + 1, 0), |m| (m.0, m.2))
}

// Each carried inline has two struts. Switch the open stack back at the
// source boundary, without closing and re-opening any real inline element.
pub(crate) fn end_prefix(
    ctx: &mut Ctx,
    builder: &mut SegBuilder,
    stack: &mut [(&Arc<ComputedStyle>, usize, u8, usize, bool)],
) {
    let segs = &mut builder.out;
    let mut fonts = Vec::with_capacity(stack.len());
    for (style, font, ..) in stack {
        let next = segs.fonts.len();
        segs.fonts.push(font_info(ctx, style));
        fonts.push((*font, next));
        *font = next;
    }
    segs.first_line_fonts = Some(fonts);
    builder.after_first_line = true;
}

impl Lines<'_, '_> {
    pub(crate) fn finish_first_line_prefix(&mut self, ctx: &mut Ctx) {
        let hyphenated = self.segs.first_line_hyphenated;
        if hyphenated {
            let at = self.pieces.iter().rposition(|p| !matches!(p.kind, PieceKind::Close(_)));
            if let Some(i) = at.filter(|&i| self.pieces[i].hyphen_end != 0) {
                let marker = self.hyphen(&self.pieces[i], ctx);
                self.width += marker.width;
                self.pieces.insert(i + 1, marker);
            }
        }
        self.finish_line(ctx, LineEnd::Wrap);
        self.consecutive_hyphens = u32::from(hyphenated);
    }

    pub(crate) fn line_text_paint(
        &self,
        style: &ComputedStyle,
        mut decoration: TextDecoration,
    ) -> (Color, TextDecoration) {
        let Some(styles) = self.first_style.filter(|_| self.first_line) else {
            return (style.inherited.color, decoration);
        };
        let fl = &styles.pseudo;
        let inherits = styles.line_color.contains(&(style as *const ComputedStyle));
        let mut color = if inherits && style.inherited.color == self.b.style.inherited.color {
            fl.inherited.color
        } else {
            style.inherited.color
        };
        let bs = &fl.box_style;
        let line = bs.paint.text_decoration_line;
        if !line.is_none() {
            if !(decoration.underline || decoration.overline || decoration.line_through) {
                decoration.color = bs.paint.text_decoration_color.unwrap_or(fl.inherited.color);
                decoration.style = bs.paint.text_decoration_style;
                decoration.thickness = bs
                    .paint
                    .text_decoration_thickness
                    .as_ref()
                    .map(|t| t.resolve(fl.inherited.font_size));
                decoration.underline_offset = bs.paint.text_underline_offset;
            }
            decoration.underline |= line.underline;
            decoration.overline |= line.overline;
            decoration.line_through |= line.line_through;
        }
        let fade = |c: Color| Color { a: (f32::from(c.a) * bs.fx.opacity.clamp(0.0, 1.0)).round() as u8, ..c };
        if bs.fx.opacity < 1.0 {
            color = fade(color);
            decoration.color = fade(decoration.color);
        }
        (color, decoration)
    }
}
