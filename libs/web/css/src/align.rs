//! CSS Box Alignment Level 3: parsing, validation, layout enum mapping,
//! shorthand expansion (`place-content`, `place-items`, `place-self`), and
//! canonical specified/computed serialization for all six alignment properties.

use crate::layout_props::{JustifyItems, JustifySelf};
use crate::prop_id::PropId;
use crate::shorthand::{Builder, Longhand};
use crate::style::{AlignContent, AlignItems, AlignSelf, Direction, JustifyContent};
use crate::tokenizer::Token;
use crate::values::{comp_ident, split_components};

/// Parsed alignment value carrying both its canonical CSS string and layout flags.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedAlign {
    canonical: String,
    base: &'static str,
    last_baseline: bool,
}

fn lower_word(c: &[Token]) -> Option<String> {
    comp_ident(c).map(str::to_ascii_lowercase)
}

fn is_content_pos(w: &str) -> bool {
    matches!(w, "center" | "start" | "end" | "flex-start" | "flex-end" | "flow-start" | "flow-end")
}

fn is_self_pos(w: &str) -> bool {
    matches!(w, "center" | "start" | "end" | "self-start" | "self-end" | "flex-start" | "flex-end" | "flow-start" | "flow-end")
}

fn is_lr(w: &str) -> bool {
    matches!(w, "left" | "right")
}

fn is_content_dist(w: &str) -> bool {
    matches!(w, "space-between" | "space-around" | "space-evenly" | "stretch")
}

fn static_kw(w: &str) -> Option<&'static str> {
    Some(match w {
        "auto" => "auto",
        "normal" => "normal",
        "stretch" => "stretch",
        "baseline" => "baseline",
        "center" => "center",
        "start" => "start",
        "end" => "end",
        "self-start" => "self-start",
        "self-end" => "self-end",
        "flow-start" | "flex-start" => "flow-start",
        "flow-end" | "flex-end" => "flow-end",
        "left" => "left",
        "right" => "right",
        "space-between" => "space-between",
        "space-around" => "space-around",
        "space-evenly" => "space-evenly",
        "anchor-center" => "anchor-center",
        "legacy" => "legacy",
        _ => return None,
    })
}

/// Parses one alignment value from the start of `comps`, returning `(ParsedAlign, consumed_count)`.
fn consume_align(id: PropId, comps: &[&[Token]]) -> Option<(ParsedAlign, usize)> {
    use PropId as P;
    let w0 = lower_word(*comps.first()?)?;
    // 2-token forms: `first|last baseline`, `safe|unsafe <pos>`, `legacy left|right|center` (either order).
    if let Some(c1) = comps.get(1) {
        if let Some(w1) = lower_word(c1) {
            if matches!(w0.as_str(), "first" | "last") && w1 == "baseline" {
                if id == P::JustifyContent {
                    return None;
                }
                let last = w0 == "last";
                return Some((ParsedAlign {
                    canonical: if last { "last baseline".into() } else { "baseline".into() },
                    base: "baseline",
                    last_baseline: last,
                }, 2));
            }
            if matches!(w0.as_str(), "safe" | "unsafe") {
                let ov = if w0 == "safe" { "safe" } else { "unsafe" };
                let ok = match id {
                    P::AlignContent => is_content_pos(&w1),
                    P::JustifyContent => is_content_pos(&w1) || is_lr(&w1),
                    P::AlignItems | P::AlignSelf => is_self_pos(&w1),
                    P::JustifyItems | P::JustifySelf => is_self_pos(&w1) || is_lr(&w1),
                    _ => false,
                };
                if ok {
                    let base = static_kw(&w1)?;
                    return Some((ParsedAlign {
                        canonical: format!("{ov} {base}"),
                        base,
                        last_baseline: false,
                    }, 2));
                }
                return None;
            }
            if id == P::JustifyItems {
                let dir = if w0 == "legacy" && matches!(w1.as_str(), "left" | "right" | "center") {
                    Some(static_kw(&w1)?)
                } else if w1 == "legacy" && matches!(w0.as_str(), "left" | "right" | "center") {
                    Some(static_kw(&w0)?)
                } else {
                    None
                };
                if let Some(base) = dir {
                    return Some((ParsedAlign {
                        canonical: format!("legacy {base}"),
                        base,
                        last_baseline: false,
                    }, 2));
                }
            }
        }
    }
    // 1-token forms.
    let ok = match id {
        P::AlignContent => {
            w0 == "normal" || w0 == "baseline" || is_content_dist(&w0) || is_content_pos(&w0)
        }
        P::JustifyContent => {
            w0 == "normal" || is_content_dist(&w0) || is_content_pos(&w0) || is_lr(&w0)
        }
        P::AlignItems => {
            matches!(w0.as_str(), "normal" | "stretch" | "baseline" | "anchor-center") || is_self_pos(&w0)
        }
        P::JustifyItems => {
            matches!(w0.as_str(), "normal" | "stretch" | "baseline" | "legacy" | "anchor-center")
                || is_self_pos(&w0)
                || is_lr(&w0)
        }
        P::AlignSelf => {
            matches!(w0.as_str(), "auto" | "normal" | "stretch" | "baseline" | "anchor-center")
                || is_self_pos(&w0)
        }
        P::JustifySelf => {
            matches!(w0.as_str(), "auto" | "normal" | "stretch" | "baseline" | "anchor-center")
                || is_self_pos(&w0)
                || is_lr(&w0)
        }
        _ => false,
    };
    if !ok {
        return None;
    }
    let base = static_kw(&w0)?;
    Some((ParsedAlign {
        canonical: base.to_owned(),
        base,
        last_baseline: false,
    }, 1))
}

fn parse_full(id: PropId, v: &[Token]) -> Option<ParsedAlign> {
    let comps = split_components(v);
    let (parsed, used) = consume_align(id, &comps)?;
    (used == comps.len()).then_some(parsed)
}

/// Canonical specified-value serialization for all six alignment longhands and three `place-*` shorthands.
pub(crate) fn serialize_specified_align(prop: &str, toks: &[Token]) -> Option<String> {
    use PropId as P;
    match prop {
        "align-content" => Some(parse_full(P::AlignContent, toks)?.canonical),
        "justify-content" => Some(parse_full(P::JustifyContent, toks)?.canonical),
        "align-items" => Some(parse_full(P::AlignItems, toks)?.canonical),
        "justify-items" => Some(parse_full(P::JustifyItems, toks)?.canonical),
        "align-self" => Some(parse_full(P::AlignSelf, toks)?.canonical),
        "justify-self" => Some(parse_full(P::JustifySelf, toks)?.canonical),
        "place-content" | "place-items" | "place-self" => {
            let (a_id, j_id) = match prop {
                "place-content" => (P::AlignContent, P::JustifyContent),
                "place-items" => (P::AlignItems, P::JustifyItems),
                _ => (P::AlignSelf, P::JustifySelf),
            };
            let (a, j) = split_place(a_id, j_id, &split_components(toks))?;
            Some(format_place(&a.canonical, &j.canonical, prop == "place-content"))
        }
        _ => None,
    }
}

pub(crate) fn format_place(align: &str, justify: &str, is_content: bool) -> String {
    if align == justify {
        return align.to_owned();
    }
    if is_content && matches!(align, "baseline" | "last baseline") && justify == "start" {
        return align.to_owned();
    }
    format!("{align} {justify}")
}

fn split_place(a_id: PropId, j_id: PropId, comps: &[&[Token]]) -> Option<(ParsedAlign, ParsedAlign)> {
    let (a, used) = consume_align(a_id, comps)?;
    let rest = &comps[used..];
    if rest.is_empty() {
        let j = if a_id == PropId::AlignContent && a.base == "baseline" {
            ParsedAlign { canonical: "start".into(), base: "start", last_baseline: false }
        } else {
            a.clone()
        };
        return Some((a, j));
    }
    let (j, used_j) = consume_align(j_id, rest)?;
    (used_j == rest.len()).then_some((a, j))
}

fn tokens_from_str(s: &str) -> Vec<Token> {
    let mut out = Vec::new();
    for (i, part) in s.split(' ').enumerate() {
        if i > 0 {
            out.push(Token::Whitespace);
        }
        out.push(Token::Ident(part.to_owned()));
    }
    out
}

/// Expands `place-content`, `place-items`, or `place-self` into its two alignment longhands.
pub(crate) fn expand_place(name: &str, comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    use PropId as P;
    let (a_id, j_id) = match name {
        "place-content" => (P::AlignContent, P::JustifyContent),
        "place-items" => (P::AlignItems, P::JustifyItems),
        "place-self" => (P::AlignSelf, P::JustifySelf),
        _ => return false,
    };
    let Some((a, j)) = split_place(a_id, j_id, comps) else { return false };
    // `place-items` does not accept `legacy` as a single value, and `place-content` rejects `left`/`right` in 1st slot (already enforced by `consume_align`).
    out.push((a_id, tokens_from_str(&a.canonical)));
    out.push((j_id, tokens_from_str(&j.canonical)));
    true
}

impl Builder<'_> {
    pub(crate) fn apply_alignment(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        let Some(parsed) = parse_full(id, v) else { return false };
        let rtl = self.inherited.direction == Direction::Rtl;
        let parent_rtl = self.parent.inherited.direction == Direction::Rtl;
        let set_css = |bx: &mut crate::style::BoxStyle, val: Option<String>| {
            if val.is_some() || bx.ext.as_ref().is_some_and(|e| e.extra(id).is_some()) {
                bx.ext.get_or_insert_with(Default::default).set_extra(id, val);
            }
        };
        match id {
            P::JustifyContent => {
                let j = match parsed.base {
                    "normal" | "stretch" | "flow-start" | "start" => JustifyContent::FlexStart,
                    "left" => if rtl { JustifyContent::FlexEnd } else { JustifyContent::FlexStart },
                    "right" => if rtl { JustifyContent::FlexStart } else { JustifyContent::FlexEnd },
                    "flow-end" | "end" => JustifyContent::FlexEnd,
                    "center" => JustifyContent::Center,
                    "space-between" => JustifyContent::SpaceBetween,
                    "space-around" => JustifyContent::SpaceAround,
                    "space-evenly" => JustifyContent::SpaceEvenly,
                    _ => return false,
                };
                self.bx.justify_content = j;
                self.bx.justify_content_stretch = matches!(parsed.base, "normal" | "stretch");
                let css = (parsed.canonical != "normal").then_some(parsed.canonical);
                set_css(&mut self.bx, css);
            }
            P::AlignContent => {
                let a = match parsed.base {
                    "normal" | "stretch" => AlignContent::Stretch,
                    "baseline" => if parsed.last_baseline { AlignContent::FlexEnd } else { AlignContent::FlexStart },
                    "flow-start" | "start" => AlignContent::FlexStart,
                    "flow-end" | "end" => AlignContent::FlexEnd,
                    "center" => AlignContent::Center,
                    "space-between" => AlignContent::SpaceBetween,
                    "space-around" => AlignContent::SpaceAround,
                    "space-evenly" => AlignContent::SpaceEvenly,
                    _ => return false,
                };
                self.bx.align_content = a;
                let css = (parsed.canonical != "normal").then_some(parsed.canonical);
                set_css(&mut self.bx, css);
            }
            P::AlignItems => {
                let a = match parsed.base {
                    "normal" => AlignItems::Normal,
                    "stretch" => AlignItems::Stretch,
                    "flow-start" | "start" | "self-start" => AlignItems::FlexStart,
                    "flow-end" | "end" | "self-end" => AlignItems::FlexEnd,
                    "center" | "anchor-center" => AlignItems::Center,
                    "baseline" => AlignItems::Baseline,
                    _ => return false,
                };
                self.bx.align_items = a;
                let css = (parsed.canonical != "normal").then_some(parsed.canonical);
                set_css(&mut self.bx, css);
            }
            P::AlignSelf => {
                let a = match parsed.base {
                    "auto" => AlignSelf::Auto,
                    "normal" => AlignSelf::Normal,
                    "stretch" => AlignSelf::Stretch,
                    "flow-start" | "start" | "self-start" => AlignSelf::FlexStart,
                    "flow-end" | "end" | "self-end" => AlignSelf::FlexEnd,
                    "center" | "anchor-center" => AlignSelf::Center,
                    "baseline" => AlignSelf::Baseline,
                    _ => return false,
                };
                self.bx.align_self = a;
                let css = (parsed.canonical != "auto").then_some(parsed.canonical);
                set_css(&mut self.bx, css);
            }
            P::JustifyItems => {
                if parsed.base == "legacy" && !parsed.canonical.contains(' ') {
                    // Bare `legacy` inherits a parent's `legacy left/right/center` (Align 3 §7.1).
                    if let Some(p_css) = self.parent.box_style.ext.as_ref().and_then(|e| e.extra(P::JustifyItems)) {
                        if p_css.starts_with("legacy ") {
                            self.bx.justify_items = self.parent.box_style.justify_items;
                            set_css(&mut self.bx, Some(p_css.to_owned()));
                            return true;
                        }
                    }
                    self.bx.justify_items = JustifyItems::Normal;
                    set_css(&mut self.bx, Some("legacy".to_owned()));
                    return true;
                }
                let j = match parsed.base {
                    "normal" => JustifyItems::Normal,
                    "stretch" => JustifyItems::Stretch,
                    "start" | "flow-start" | "self-start" => JustifyItems::Start,
                    "end" | "flow-end" | "self-end" => JustifyItems::End,
                    "left" => if rtl { JustifyItems::End } else { JustifyItems::Start },
                    "right" => if rtl { JustifyItems::Start } else { JustifyItems::End },
                    "center" | "anchor-center" => JustifyItems::Center,
                    "baseline" => if parsed.last_baseline { JustifyItems::End } else { JustifyItems::Start },
                    _ => return false,
                };
                self.bx.justify_items = j;
                let css = (parsed.canonical != "normal").then_some(parsed.canonical);
                set_css(&mut self.bx, css);
            }
            P::JustifySelf => {
                let flip_self = rtl != parent_rtl;
                let j = match parsed.base {
                    "auto" => JustifySelf::Auto,
                    "normal" => JustifySelf::Normal,
                    "stretch" => JustifySelf::Stretch,
                    "start" | "flow-start" => JustifySelf::Start,
                    "end" | "flow-end" => JustifySelf::End,
                    "self-start" => if flip_self { JustifySelf::End } else { JustifySelf::Start },
                    "self-end" => if flip_self { JustifySelf::Start } else { JustifySelf::End },
                    "left" => if parent_rtl { JustifySelf::End } else { JustifySelf::Start },
                    "right" => if parent_rtl { JustifySelf::Start } else { JustifySelf::End },
                    "center" | "anchor-center" => JustifySelf::Center,
                    "baseline" => if parsed.last_baseline { JustifySelf::End } else { JustifySelf::Start },
                    _ => return false,
                };
                self.bx.justify_self = j;
                let css = (parsed.canonical != "auto").then_some(parsed.canonical);
                set_css(&mut self.bx, css);
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn copy_alignment(&mut self, id: PropId, sb: &crate::style::BoxStyle) {
        use PropId as P;
        match id {
            P::JustifyContent => {
                self.bx.justify_content = sb.justify_content;
                self.bx.justify_content_stretch = sb.justify_content_stretch;
            }
            P::AlignItems => self.bx.align_items = sb.align_items,
            P::AlignSelf => self.bx.align_self = sb.align_self,
            P::AlignContent => self.bx.align_content = sb.align_content,
            P::JustifyItems => self.bx.justify_items = sb.justify_items,
            P::JustifySelf => self.bx.justify_self = sb.justify_self,
            _ => {}
        }
        let css = sb.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned);
        if css.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.extra(id).is_some()) {
            self.bx.ext.get_or_insert_with(Default::default).set_extra(id, css);
        }
    }
}

/// Serializes computed alignment longhands and `place-*` shorthands for `getComputedStyle`.
pub(crate) fn serialize_computed_align(b: &crate::style::BoxStyle, key: &str) -> Option<String> {
    use PropId as P;
    fn kw(val: impl std::fmt::Debug) -> String {
        let mut css = String::new();
        for c in format!("{val:?}").chars() {
            if c.is_ascii_uppercase() && !css.is_empty() { css.push('-'); }
            css.push(c.to_ascii_lowercase());
        }
        css
    }
    let get = |id: PropId| -> String {
        if let Some(s) = b.ext.as_ref().and_then(|e| e.extra(id)) {
            return s.to_owned();
        }
        match id {
            P::JustifyContent => {
                if b.justify_content == JustifyContent::FlexStart && b.justify_content_stretch {
                    "normal".into()
                } else {
                    kw(b.justify_content)
                }
            }
            P::AlignContent => {
                if b.align_content == AlignContent::Stretch { "normal".into() } else { kw(b.align_content) }
            }
            P::AlignItems => kw(b.align_items),
            P::AlignSelf => kw(b.align_self),
            P::JustifyItems => kw(b.justify_items),
            P::JustifySelf => kw(b.justify_self),
            _ => String::new(),
        }
    };
    Some(match key {
        "justify-content" => get(P::JustifyContent),
        "align-content" => get(P::AlignContent),
        "align-items" => get(P::AlignItems),
        "align-self" => get(P::AlignSelf),
        "justify-items" => get(P::JustifyItems),
        "justify-self" => get(P::JustifySelf),
        "place-content" => format_place(&get(P::AlignContent), &get(P::JustifyContent), true),
        "place-items" => format_place(&get(P::AlignItems), &get(P::JustifyItems), false),
        "place-self" => format_place(&get(P::AlignSelf), &get(P::JustifySelf), false),
        _ => return None,
    })
}
