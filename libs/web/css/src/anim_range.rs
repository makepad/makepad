#![forbid(unsafe_code)]
//! Scroll-driven Animations §4: timeline and attachment-range values.
use crate::calc::parse_length_percentage;
use crate::cssom_serialize::lp_computed;
use crate::cssom_specified::ser_lp;
use crate::props_ext::{same, Comps, Val};
use crate::shorthand::{ident_in, Longhand};
use crate::values::{comp_function, comp_ident, components};
use crate::{LengthCtx, PropId, Token};

pub(crate) const NAMES: &[&str] = &["cover", "contain", "entry", "exit", "entry-crossing", "exit-crossing"];

fn list(c: &Comps<'_>, parse: impl Fn(&Comps<'_>) -> Option<Val>) -> Option<Val> {
    let mut spec = Vec::new();
    let mut comp = Vec::new();
    for item in c.split(|part| matches!(*part, [Token::Comma])) {
        let v = parse(item)?;
        spec.push(v.spec);
        comp.push(v.comp);
    }
    Some(Val { spec: spec.join(", "), comp: comp.join(", ") })
}

fn offset(c: &[Token], ctx: &LengthCtx) -> Option<Val> {
    let length = parse_length_percentage(c, ctx)?;
    Some(Val { spec: ser_lp(c)?, comp: lp_computed(&length) })
}

pub(crate) fn boundary(c: &Comps<'_>, ctx: &LengthCtx, default: &str) -> Option<Val> {
    list(c, |item| match item {
        [one] if ident_in(one, NAMES) || ident_in(one, &["normal"]) => same(comp_ident(one)?.to_ascii_lowercase()),
        [one] => offset(one, ctx),
        [name, value] if ident_in(name, NAMES) => {
            let name = comp_ident(name)?.to_ascii_lowercase();
            let value = offset(value, ctx)?;
            let append = |offset: String| if offset == default { name.clone() } else { format!("{name} {offset}") };
            Some(Val { spec: append(value.spec), comp: append(value.comp) })
        }
        _ => None,
    })
}

pub(crate) fn expand(c: &Comps<'_>, out: &mut Vec<Longhand>) -> bool {
    let mut columns = [Vec::new(), Vec::new()];
    let ctx = LengthCtx::default();
    let normal = [Token::Ident("normal".into())];
    for item in c.split(|p| matches!(*p, [Token::Comma])) {
        let Some(first) = item.first() else { return false };
        let named = ident_in(first, NAMES);
        let count = if named && item.get(1).is_some_and(|p| comp_ident(p).is_none()) { 2 } else { 1 };
        let (start, end) = item.split_at(count);
        let implied = [if named { *first } else { normal.as_slice() }];
        let end = if end.is_empty() { &implied[..] } else { end };
        for (i, parts) in [start, end].into_iter().enumerate() {
            if boundary(parts, &ctx, ["0%", "100%"][i]).is_none() {
                return false;
            }
            if !columns[i].is_empty() {
                columns[i].extend([Token::Comma, Token::Whitespace]);
            }
            for (j, part) in parts.iter().enumerate() {
                if j != 0 { columns[i].push(Token::Whitespace); }
                columns[i].extend_from_slice(part);
            }
        }
    }
    let [start, end] = columns;
    out.push((PropId::AnimationRangeStart, start));
    out.push((PropId::AnimationRangeEnd, end));
    true
}

pub(crate) fn format_range(start: &str, end: &str) -> String {
    // Commas inside a math function never separate ranges.
    let starts = crate::tokenize(start);
    let ends = crate::tokenize(end);
    let a = crate::values::split_commas(&starts);
    let b = crate::values::split_commas(&ends);
    if a.len() != b.len() { return String::new(); }
    a.into_iter().zip(b).map(|(s, e)| {
        let s = crate::tokenizer::serialize(crate::shorthand::trim(s));
        let e = crate::tokenizer::serialize(crate::shorthand::trim(e));
        let first = s.split_ascii_whitespace().next().unwrap_or("");
        let named = NAMES.contains(&first);
        if (named && e == first) || (!named && matches!(e.as_str(), "normal" | "100%")) {
            s
        } else if named && s == first && e != "normal" && !NAMES.contains(&e.split_ascii_whitespace().next().unwrap_or("")) {
            // Without the start offset a bare end length would belong to the start.
            format!("{s} 0% {e}")
        } else {
            format!("{s} {e}")
        }
    }).collect::<Vec<_>>().join(", ")
}

pub(crate) fn timeline(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    list(c, |item| {
        let [one] = item else { return None };
        if let Some(name) = comp_ident(one) {
            if ident_in(one, &["auto", "none"]) { return same(name.to_ascii_lowercase()); }
            return (name.starts_with("--") && name.len() > 2).then(|| crate::cssom::css_escape(name)).and_then(same);
        }
        let (name, args) = comp_function(one)?;
        let scroll = name.eq_ignore_ascii_case("scroll");
        if !scroll && !name.eq_ignore_ascii_case("view") { return None; }
        let mut axis = None;
        let mut scroller = None;
        let mut insets = Vec::new();
        let mut insets_done = false;
        for part in components(args) {
            if ident_in(part, &["block", "inline", "x", "y"]) && axis.is_none() {
                insets_done = !insets.is_empty();
                axis = Some(comp_ident(part)?.to_ascii_lowercase());
            } else if scroll && ident_in(part, &["nearest", "root", "self"]) && scroller.is_none() {
                scroller = Some(comp_ident(part)?.to_ascii_lowercase());
            } else if !scroll && !insets_done && insets.len() < 2 {
                insets.push(if ident_in(part, &["auto"]) { same("auto".into())? } else { offset(part, ctx)? });
            } else {
                return None;
            }
        }
        let format = |computed| {
            let mut fields = Vec::new();
            if let Some(v) = &scroller { if v != "nearest" { fields.push(v.as_str()); } }
            if let Some(v) = &axis { if v != "block" { fields.push(v.as_str()); } }
            let mut inset: Vec<_> = insets.iter().map(|v| if computed { v.comp.as_str() } else { v.spec.as_str() }).collect();
            inset.dedup();
            if inset != ["auto"] { fields.extend(inset); }
            format!("{}({})", if scroll { "scroll" } else { "view" }, fields.join(" "))
        };
        Some(Val { spec: format(false), comp: format(true) })
    })
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};
    use crate::{get_inline_property, parse_inline_style, validate_declaration, StyleEngine};

    #[test]
    fn range_lists_keep_nondefault_offsets() {
        let css = "font-size:10px;animation-range:entry 0% exit 0%, cover 2em, 10% normal";
        assert_eq!(get_inline_property(css, "animation-range"), "entry exit 0%, cover 2em, 10%");
        assert_eq!(get_inline_property(css, "animation-range-end"), "exit 0%, cover, normal");
        assert_eq!(get_inline_property("animation-range:entry 0% 40%", "animation-range"), "entry 0% 40%");
        let decls = parse_inline_style("animation-range-end: entry 100%, exit 0%");
        assert_eq!(decls[0].declaration_value_text(), "entry, exit 0%");
        let s = StyleEngine::new().compute_style(El("div"), None, &parse_inline_style(css), Default::default());
        assert_eq!(read(&s, "animation-range"), "entry exit 0%, cover 20px, 10%");
        assert_eq!(read(&s, "animation-range-start"), "entry, cover 20px, 10%");
        assert!(validate_declaration("animation-range", "50% entry 0s").is_none());
        assert!(validate_declaration("animation-range-end", "normal 12px").is_none());
        assert!(validate_declaration("animation-range", "exit,").is_none());
    }

    #[test]
    fn reset_only_timeline_and_auto_duration() {
        let engine = StyleEngine::new();
        let style = |s| engine.compute_style(El("div"), None, &parse_inline_style(s), Default::default());
        let s = style("animation-duration:auto,0s;animation-timeline:scroll(block root), view(inline 10%)");
        assert_eq!(read(&s, "animation-duration"), "auto, 0s");
        assert_eq!(read(&s, "animation-timeline"), "scroll(root), view(inline 10%)");
        let css = "animation-range:exit; animation-timeline:--hero; animation:slide, fade 1s";
        let s = style(css);
        assert_eq!(read(&s, "animation-range"), "normal");
        assert_eq!(read(&s, "animation-timeline"), "auto");
        assert_eq!(read(&s, "animation-duration"), "0s, 1s");
        assert_eq!(get_inline_property(css, "animation-duration"), "auto, 1s");
        assert!(validate_declaration("animation-timeline", "scroll(root self)").is_none());
    }
}
