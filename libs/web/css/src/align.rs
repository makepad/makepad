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

/// The specified form of a keyword: `flex-start` / `flex-end` keep their spelling, which only
/// the computed value maps to `flow-start` / `flow-end`.
fn spec_kw(w: &str) -> Option<&'static str> {
    match w {
        "flex-start" => Some("flex-start"),
        "flex-end" => Some("flex-end"),
        _ => static_kw(w),
    }
}

/// The computed form of a canonical specified value.
fn computed_kw(canonical: String) -> String {
    match canonical.rsplit_once(' ') {
        Some((head, "flex-start")) => format!("{head} flow-start"),
        Some((head, "flex-end")) => format!("{head} flow-end"),
        None if canonical == "flex-start" => "flow-start".into(),
        None if canonical == "flex-end" => "flow-end".into(),
        _ => canonical,
    }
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
                    P::AlignItems | P::JustifyItems | P::AlignSelf | P::JustifySelf => {
                        w1 == "normal" || is_self_pos(&w1)
                            || matches!(id, P::JustifyItems | P::JustifySelf) && is_lr(&w1)
                            || matches!(id, P::AlignSelf | P::JustifySelf) && w1 == "anchor-center"
                    }
                    _ => false,
                };
                if ok {
                    let base = static_kw(&w1)?;
                    return Some((ParsedAlign {
                        canonical: format!("{ov} {}", spec_kw(&w1)?),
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
            matches!(w0.as_str(), "normal" | "stretch" | "baseline") || is_self_pos(&w0)
        }
        P::JustifyItems => {
            matches!(w0.as_str(), "normal" | "stretch" | "baseline" | "legacy")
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
        canonical: spec_kw(&w0)?.to_owned(),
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
            Some(crate::props_ext::format_pair(&a.canonical, &j.canonical))
        }
        _ => None,
    }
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
    out.push((a_id, crate::shorthand::keyword_tokens(&a.canonical)));
    out.push((j_id, crate::shorthand::keyword_tokens(&j.canonical)));
    true
}

impl crate::style::BoxStyle {
    pub(crate) fn legacy_justify_items(&self) -> Option<&'static str> {
        match self.ext.as_ref()?.extra(PropId::JustifyItems)? {
            "legacy left" => Some("legacy left"),
            "legacy center" => Some("legacy center"),
            "legacy right" => Some("legacy right"),
            _ => None,
        }
    }
}

impl Builder<'_> {
    /// The initial `legacy` takes a parent's legacy alignment, otherwise `normal`.
    /// Resolve physical left and right in the child's own direction.
    pub(crate) fn initial_justify_items(&mut self) {
        let css = self.parent.box_style.legacy_justify_items();
        let value = match css {
            Some("legacy center") => JustifyItems::Center,
            Some(side) if (side == "legacy left") == (self.inherited.direction == Direction::Ltr) => JustifyItems::Start,
            Some(_) => JustifyItems::End,
            None => JustifyItems::Normal,
        };
        if self.bx.grid.justify_items != value {
            self.bx.grid_mut().justify_items = value;
        }
        self.bx.set_extra(PropId::JustifyItems, css.map(str::to_owned));
    }

    pub(crate) fn apply_alignment(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        let Some(parsed) = parse_full(id, v) else { return false };
        let rtl = self.inherited.direction == Direction::Rtl;
        let parent_rtl = self.parent.inherited.direction == Direction::Rtl;
        let set_css = |bx: &mut crate::style::BoxStyle, val: Option<String>| {
            bx.set_extra(id, val.map(computed_kw));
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
                    "center" => AlignItems::Center,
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
                if parsed.base == "legacy" {
                    self.initial_justify_items();
                    return true;
                }
                let j = match parsed.base {
                    "normal" => JustifyItems::Normal,
                    "stretch" => JustifyItems::Stretch,
                    "start" | "flow-start" | "self-start" => JustifyItems::Start,
                    "end" | "flow-end" | "self-end" => JustifyItems::End,
                    "left" => if rtl { JustifyItems::End } else { JustifyItems::Start },
                    "right" => if rtl { JustifyItems::Start } else { JustifyItems::End },
                    "center" => JustifyItems::Center,
                    "baseline" => if parsed.last_baseline { JustifyItems::End } else { JustifyItems::Start },
                    _ => return false,
                };
                self.bx.grid_mut().justify_items = j;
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
                self.bx.grid_mut().justify_self = j;
                let css = (parsed.canonical != "auto").then_some(parsed.canonical);
                set_css(&mut self.bx, css);
            }
            _ => return false,
        }
        true
    }
}

impl crate::style::BoxStyle {
    pub(crate) fn copy_alignment(&mut self, id: PropId, sb: &crate::style::BoxStyle) {
        use PropId as P;
        match id {
            P::JustifyContent => {
                self.justify_content = sb.justify_content;
                self.justify_content_stretch = sb.justify_content_stretch;
            }
            P::AlignItems => self.align_items = sb.align_items,
            P::AlignSelf => self.align_self = sb.align_self,
            P::AlignContent => self.align_content = sb.align_content,
            P::JustifyItems => self.grid_mut().justify_items = sb.grid.justify_items,
            P::JustifySelf => self.grid_mut().justify_self = sb.grid.justify_self,
            _ => {}
        }
        let css = sb.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned);
        self.set_extra(id, css);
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
            P::JustifyItems => kw(b.grid.justify_items),
            P::JustifySelf => kw(b.grid.justify_self),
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
        "place-content" => crate::props_ext::format_pair(&get(P::AlignContent), &get(P::JustifyContent)),
        "place-items" => crate::props_ext::format_pair(&get(P::AlignItems), &get(P::JustifyItems)),
        "place-self" => crate::props_ext::format_pair(&get(P::AlignSelf), &get(P::JustifySelf)),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};
    use crate::{parse_inline_style, StyleEngine};

    #[test]
    fn gaps_expose_computed_values_before_layout_resolution() {
        let engine = StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &parse_inline_style(css), Default::default());
        assert_eq!(read(&style(""), "grid-gap"), "normal");
        let zoomed = style("zoom:10");
        for parent in [None, Some(&zoomed)] {
            for reset in ["", "gap:initial", "all:initial"] {
                let s = engine.compute_style(El("div"), parent, &parse_inline_style(&format!("{reset};zoom:10")), Default::default());
                assert_eq!(read(&s, "column-gap"), "normal");
                assert_eq!(read(&s, "row-gap"), "normal");
            }
        }
        assert_eq!(read(&style("gap: normal 0"), "gap"), "normal 0px");
        assert_eq!(read(&style("gap: 25% 25%"), "gap"), "25%");
        let s = style("gap: calc(20% + 10px) 25%");
        assert_eq!(read(&s, "grid-row-gap"), "calc(20% + 10px)");
        assert_eq!(read(&s, "column-gap"), "25%");
        assert_eq!(read(&s, "gap"), "calc(20% + 10px) 25%");
    }

    #[test]
    fn computed_alignment_expands_baseline_and_resolves_legacy() {
        let engine = StyleEngine::new();
        let style = |css: &str, parent| engine.compute_style(El("div"), parent, &parse_inline_style(css), Default::default());
        let parent = style("place-items: unsafe normal legacy left", None);
        assert_eq!(read(&parent, "place-items"), "unsafe normal legacy left");
        let child = style("direction: rtl", Some(&parent));
        assert_eq!(read(&child, "justify-items"), "legacy left");
        assert_eq!(child.box_style.grid.justify_items, super::JustifyItems::End);
        assert_eq!(read(&style("justify-items: normal", Some(&parent)), "justify-items"), "normal");
        assert_eq!(read(&style("justify-items: end; justify-items: initial", Some(&parent)), "justify-items"), "legacy left");
        assert_eq!(read(&style("justify-items: legacy", Some(&parent)), "justify-items"), "legacy left");
        assert_eq!(read(&style("justify-items: legacy", None), "justify-items"), "normal");
        assert_eq!(read(&style("place-content: baseline", None), "place-content"), "baseline start");
    }

    #[test]
    fn self_alignment_takes_an_overflow_position_before_normal() {
        let spec = |p: &str, v: &str| crate::cssom::get_inline_property(&format!("{p}: {v}"), p);
        for p in ["align-self", "justify-self", "place-self", "align-items", "justify-items", "place-items"] {
            assert_eq!(spec(p, "unsafe normal"), "unsafe normal", "{p}");
            assert_eq!(spec(p, "safe normal"), "safe normal", "{p}");
        }
        assert_eq!(spec("align-content", "unsafe normal"), "");
        assert_eq!(spec("place-items", "safe normal unsafe normal"), "safe normal unsafe normal");
        assert_eq!(spec("place-items", "anchor-center"), "");
        assert_eq!(spec("place-self", "anchor-center"), "anchor-center");
        assert_eq!(spec("place-content", "first baseline"), "baseline start");
        assert_eq!(spec("place-content", "last baseline start"), "last baseline start");
    }
}
