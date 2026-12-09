#![forbid(unsafe_code)]
//! HTML responsive image candidate parsing and selection.

use makepad_web_css::{parse_media_query_list, tokenizer::{tokenize, Token}, ViewportCtx};
use makepad_web_dom::{Dom, Namespace, NodeId};
use makepad_web_net::Url;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SrcsetCandidate {
    pub url: String,
    pub descriptor: SrcsetDescriptor,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SrcsetDescriptor {
    Density(f32),
    Width(f32),
}

fn html_space(c: char) -> bool { matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0c') }

fn positive_integer(s: &str) -> Option<f32> {
    if !s.bytes().all(|b| b.is_ascii_digit()) { return None; }
    s.parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.)
}

fn descriptor(text: &str) -> Option<SrcsetDescriptor> {
    let (mut width, mut density, mut height) = (None, None, None);
    for token in text.split(html_space).filter(|t| !t.is_empty()) {
        if let Some(w) = token.strip_suffix('w').filter(|_| width.is_none()) {
            width = Some(positive_integer(w)?);
        } else if let Some(h) = token.strip_suffix('h').filter(|_| height.is_none()) {
            height = Some(positive_integer(h)?);
        } else if let Some(x) = token.strip_suffix('x').filter(|_| density.is_none()) {
            if x.starts_with('+') || x.split(['e', 'E']).next()?.ends_with('.') { return None; }
            density = Some(x.parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.)?);
        } else { return None; }
    }
    match (width, density, height) {
        (Some(w), None, _) => Some(SrcsetDescriptor::Width(w)),
        (None, d, None) => Some(SrcsetDescriptor::Density(d.unwrap_or(1.))),
        _ => None,
    }
}

/// A URL token includes its embedded commas. Only trailing commas and commas
/// outside parentheses in the descriptor list delimit candidates.
pub(crate) fn parse_srcset(mut raw: &str) -> Vec<SrcsetCandidate> {
    let mut out = Vec::new();
    loop {
        raw = raw.trim_start_matches(|c| html_space(c) || c == ',');
        if raw.is_empty() { break; }
        let end = raw.find(html_space).unwrap_or(raw.len());
        let token = &raw[..end];
        raw = &raw[end..];
        let url = token.trim_end_matches(',');
        let desc = if url.len() < token.len() {
            Some(SrcsetDescriptor::Density(1.))
        } else {
            let mut in_parens = false;
            let end = raw.find(|c| match c {
                '(' => { in_parens = true; false }
                ')' => { in_parens = false; false }
                ',' => !in_parens,
                _ => false,
            }).unwrap_or(raw.len());
            let descriptors = &raw[..end];
            raw = &raw[end..];
            descriptor(descriptors)
        };
        if let Some(descriptor) = desc {
            out.push(SrcsetCandidate { url: url.to_owned(), descriptor });
        }
    }
    out
}

pub(crate) fn eval_sizes(attr: Option<&str>, vp: &ViewportCtx) -> f32 {
    for size in attr.unwrap_or("").split(',') {
        let tokens = tokenize(size.trim());
        let Some((length, condition)) = tokens.split_last() else { continue };
        let px = match length {
            Token::Dimension { value, unit, .. } => match unit.to_ascii_lowercase().as_str() {
                "px" => *value, "vw" => vp.width * value / 100., "vh" => vp.height * value / 100.,
                "em" | "rem" => 16. * value, _ => continue,
            },
            Token::Number { value: 0., .. } => 0.,
            _ => continue,
        };
        if px.is_finite() && px >= 0. && (condition.is_empty() || parse_media_query_list(condition).matches(vp)) {
            return px;
        }
    }
    vp.width
}

pub(crate) fn supports_image_mime(mime: &str) -> bool {
    matches!(mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif" | "image/bmp" |
        "image/x-icon" | "image/vnd.microsoft.icon" | "image/qoi" | "image/svg+xml")
}

pub(crate) fn responsive(dom: &Dom, img: NodeId) -> bool {
    dom.has_attr(img, "srcset") || dom.parent(img).is_some_and(|p| dom.is_element(p, Namespace::Html, "picture"))
}

/// The candidate for the viewport's pixel density and its own effective density (a `w`
/// descriptor's width over the `sizes` slot), never below 0.001.
fn choose<'a>(candidates: &'a [SrcsetCandidate], sizes: Option<&str>, vp: &ViewportCtx) -> Option<(f32, &'a str)> {
    let slot = eval_sizes(sizes, vp);
    let mut best = None;
    for c in candidates {
        let density = match c.descriptor {
            SrcsetDescriptor::Density(d) => d,
            SrcsetDescriptor::Width(w) => w / slot,
        };
        let better = best.is_none_or(|(prev, _)| {
            if prev < vp.dpi { density > prev } else { density >= vp.dpi && density < prev }
        });
        if better { best = Some((density, c.url.as_str())); }
    }
    best.map(|(d, url)| (if d.is_finite() { d.max(1e-3) } else { 1.0 }, url))
}

/// The URL an `<img>` (or its `<picture>`'s `<source>`) selects and the density of that
/// candidate: the picture's natural size divided by it is the image's (HTML §4.8.4.3.7), so a
/// 100×50 picture chosen at `0.5x` is 200×100. `src` alone is `1x`.
pub(crate) fn resolve_img_source(dom: &Dom, img: NodeId, base: &Url, vp: &ViewportCtx) -> Option<(Url, f32)> {
    let el = dom.element_data(img)?;
    let resolve = |raw: &str| {
        let url = Url::parse_with_base(raw.trim(), base).ok()?;
        (!(matches!(url.scheme(), "http" | "https") && Url::contains_dangling_markup(raw))).then_some(url)
    };
    if let Some(p) = dom.parent(img).filter(|&p| dom.is_element(p, Namespace::Html, "picture")) {
        for n in dom.children(p).take_while(|&n| n != img) {
            let Some(source) = dom.element_data(n).filter(|e| e.is_html("source")) else { continue };
            if source.attr("type").is_some_and(|s| !s.trim().is_empty() && !supports_image_mime(s))
                || source.attr("media").is_some_and(|s| !s.trim().is_empty() && !parse_media_query_list(&tokenize(s)).matches(vp)) { continue; }
            let candidates = source.attr("srcset").map(parse_srcset).unwrap_or_default();
            if let Some((density, raw)) = choose(&candidates, source.attr("sizes"), vp) {
                return resolve(raw).map(|u| (u, density));
            }
        }
    }
    let src = el.attr("src").filter(|s| !s.trim().is_empty());
    let mut candidates = el.attr("srcset").map(parse_srcset).unwrap_or_default();
    if candidates.is_empty() { return resolve(src?).map(|u| (u, 1.0)); }
    if let Some(src) = src.filter(|_| candidates.iter().all(|c| matches!(c.descriptor, SrcsetDescriptor::Density(d) if d != 1.))) {
        candidates.push(SrcsetCandidate { url: src.to_owned(), descriptor: SrcsetDescriptor::Density(1.) });
    }
    let (density, raw) = choose(&candidates, el.attr("sizes"), vp)?;
    resolve(raw).map(|u| (u, density))
}
