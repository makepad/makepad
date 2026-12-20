#![forbid(unsafe_code)]
//! HTML responsive image candidate parsing and selection.

use makepad_web_css::media::{Condition, MediaFeature, MediaValue};
use makepad_web_css::{parse_media_query_list, tokenizer::{tokenize, Token}, ViewportCtx};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeId};
use makepad_web_net::Url;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SrcsetCandidate {
    pub url: String,
    pub descriptor: SrcsetDescriptor,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SrcsetDescriptor {
    Density(f32),
    /// The `w` descriptor, with the `h` one that came with it.
    Width(f32, Option<f32>),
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
        (Some(w), None, h) => Some(SrcsetDescriptor::Width(w, h)),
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

/// The slot a `sizes` entry describes, in CSS px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SourceSize {
    Width(f32),
    /// `contain <width> <height>` or `cover <width> <height>`: the width of a picture fitted
    /// into that box, which depends on each candidate's aspect ratio.
    Fit { cover: bool, width: f32, height: f32 },
}

impl SourceSize {
    /// The width for a picture `ratio` wide per unit of height; the box's own with no ratio.
    fn width(self, ratio: Option<f32>) -> f32 {
        match (self, ratio) {
            (Self::Width(w), _) | (Self::Fit { width: w, .. }, None) => w,
            (Self::Fit { cover: true, width, height }, Some(r)) => width.max(height * r),
            (Self::Fit { cover: false, width, height }, Some(r)) => width.min(height * r),
        }
    }
}

/// HTML "parse a sizes attribute": the first entry whose media condition matches and whose
/// size is valid, else `100vw`. `auto` is the rendered width of an image that
/// [allows it](allows_auto_sizes), and is passed over for one that is not rendered.
fn eval_sizes(attr: Option<&str>, auto: Option<SourceSize>, vp: &ViewportCtx) -> SourceSize {
    let mut tokens = tokenize(attr.unwrap_or(""));
    // CSS closes the blocks still open at the end of its input.
    let mut open = Vec::new();
    for t in &tokens {
        match t {
            Token::LeftParen | Token::Function(_) => open.push(Token::RightParen),
            Token::LeftBracket => open.push(Token::RightBracket),
            Token::LeftBrace => open.push(Token::RightBrace),
            t if open.last() == Some(t) => { open.pop(); }
            _ => {}
        }
    }
    tokens.extend(open.into_iter().rev());
    // A closer that matches no open block makes its entry invalid.
    let (mut blocks, mut start, mut stray) = (Vec::new(), 0, false);
    for i in 0..=tokens.len() {
        match tokens.get(i) {
            Some(Token::LeftParen | Token::Function(_)) => blocks.push(Token::RightParen),
            Some(Token::LeftBracket) => blocks.push(Token::RightBracket),
            Some(Token::LeftBrace) => blocks.push(Token::RightBrace),
            Some(t @ (Token::RightParen | Token::RightBracket | Token::RightBrace)) => {
                if blocks.last() == Some(t) { blocks.pop(); } else { stray = true; }
            }
            Some(Token::Comma) | None if blocks.is_empty() => {
                let entry = &tokens[start..i];
                if matches!(trimmed(entry), [Token::Ident(w)] if w.eq_ignore_ascii_case("auto")) {
                    if let Some(size) = auto { return size; }
                }
                if let Some(size) = source_size(entry, vp).filter(|_| !stray) { return size; }
                (start, stray) = (i + 1, false);
            }
            _ => {}
        }
    }
    SourceSize::Width(vp.width)
}

fn trimmed(mut tokens: &[Token]) -> &[Token] {
    while let [Token::Whitespace, rest @ ..] = tokens { tokens = rest; }
    while let [rest @ .., Token::Whitespace] = tokens { tokens = rest; }
    tokens
}

/// HTML "allows auto-sizes": a lazy `<img>` whose `sizes` starts with `auto`.
pub(crate) fn allows_auto_sizes(el: &ElementData) -> bool {
    el.is_html("img")
        && el.attr("loading").is_some_and(|v| v.trim_matches(html_space).eq_ignore_ascii_case("lazy"))
        && el.attr("sizes").is_some_and(|s| s.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("auto"))
            && matches!(s.as_bytes().get(4), None | Some(b',')))
}

/// Splits the last component value (a token, or a function with its block) off `tokens`,
/// trailing whitespace aside.
fn split_last(mut tokens: &[Token]) -> Option<(&[Token], &[Token])> {
    while let [rest @ .., Token::Whitespace] = tokens { tokens = rest; }
    let mut at = tokens.len().checked_sub(1)?;
    if tokens[at] == Token::RightParen {
        let mut depth = 0usize;
        loop {
            match &tokens[at] {
                Token::RightParen => depth += 1,
                Token::LeftParen | Token::Function(_) => depth -= 1,
                _ => {}
            }
            if depth == 0 { break; }
            at = at.checked_sub(1)?;
        }
    }
    Some(tokens.split_at(at))
}

/// `contain <length> <length>` or `cover <length> <length>` at the end of `entry`, with the
/// tokens before it.
fn fit_size<'a>(entry: &'a [Token], vp: &ViewportCtx) -> Option<(&'a [Token], SourceSize)> {
    let (rest, height) = split_last(entry)?;
    let (rest, width) = split_last(rest)?;
    let (condition, keyword) = split_last(rest)?;
    let cover = match keyword {
        [Token::Ident(k)] if k.eq_ignore_ascii_case("cover") => true,
        [Token::Ident(k)] if k.eq_ignore_ascii_case("contain") => false,
        _ => return None,
    };
    Some((condition, SourceSize::Fit { cover, width: source_length(width, vp)?, height: source_length(height, vp)? }))
}

/// One `sizes` entry: an optional media condition, then a length or a fitted box.
fn source_size(entry: &[Token], vp: &ViewportCtx) -> Option<SourceSize> {
    let (condition, size) = match fit_size(entry, vp) {
        Some(fit) => fit,
        None => {
            let (condition, length) = split_last(entry)?;
            // A block that is not a function's is a condition with no size after it.
            if matches!(length.first(), Some(Token::LeftParen)) { return None; }
            (condition, SourceSize::Width(source_length(length, vp)?))
        }
    };
    let condition = match condition.iter().position(|t| *t != Token::Whitespace) {
        Some(first) => &condition[first..],
        None => return Some(size),
    };
    // A media condition only: media types are not allowed here.
    let negated = matches!(&condition[0], Token::Ident(s) if s.eq_ignore_ascii_case("not"))
        && matches!(condition[1..].iter().find(|t| **t != Token::Whitespace), Some(Token::LeftParen | Token::Function(_)));
    let starts_block = matches!(condition[0], Token::LeftParen | Token::Function(_));
    ((negated || starts_block) && parse_media_query_list(condition).matches(vp)).then_some(size)
}

/// A non-negative `<length>` in CSS px. Font-relative units use the initial font; the math
/// functions and units are the media-feature evaluator's, with viewport units filled in here.
fn source_length(length: &[Token], vp: &ViewportCtx) -> Option<f32> {
    match length {
        [Token::Number { value, .. }] => return (*value == 0.).then_some(0.),
        [Token::Dimension { .. }] | [Token::Function(_), ..] => {}
        _ => return None,
    }
    let mut query = vec![Token::LeftParen, Token::Ident("width".into()), Token::Colon];
    query.extend(length.iter().cloned().map(|mut t| {
        if let Token::Dimension { value, unit, .. } = &mut t {
            let u = unit.to_ascii_lowercase();
            let basis = match u.trim_start_matches(['s', 'l', 'd']) {
                "vw" | "vi" => Some(vp.width),
                "vh" | "vb" => Some(vp.height),
                "vmin" => Some(vp.width.min(vp.height)),
                "vmax" => Some(vp.width.max(vp.height)),
                _ => None,
            };
            if let Some(basis) = basis {
                *value = *value * basis / 100.;
                *unit = "px".into();
            }
        }
        t
    }));
    query.push(Token::RightParen);
    let list = parse_media_query_list(&query);
    match list.queries.first()?.condition.as_ref()? {
        // A math function that resolves below zero is clamped; a plain negative length is invalid.
        Condition::Leaf(MediaFeature { value: MediaValue::Length(px), .. }) if px.is_finite() => {
            if matches!(length[0], Token::Function(_)) { Some(px.max(0.)) } else { (*px >= 0.).then_some(*px) }
        }
        _ => None,
    }
}

pub(crate) fn supports_image_mime(mime: &str) -> bool {
    matches!(mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif" | "image/bmp" |
        "image/x-icon" | "image/vnd.microsoft.icon" | "image/qoi" | "image/svg+xml")
}

pub(crate) fn responsive(dom: &Dom, img: NodeId) -> bool {
    dom.has_attr(img, "srcset") || dom.parent(img).is_some_and(|p| dom.is_element(p, Namespace::Html, "picture"))
}

/// Width over height from the `width` and `height` attributes of `n`.
fn attr_ratio(dom: &Dom, n: NodeId) -> Option<f32> {
    let dimension = |key| dom.get_attr(n, key)?.trim_matches(html_space).parse::<f32>().ok()
        .filter(|v| v.is_finite() && *v > 0.);
    Some(dimension("width")? / dimension("height")?)
}

/// The candidate for the viewport's pixel density and its own effective density (a `w`
/// descriptor's width over the `sizes` slot), never below 0.001. A fitted slot takes each
/// candidate's aspect ratio from its `h` descriptor, else `ratio`.
fn choose<'a>(candidates: &'a [SrcsetCandidate], sizes: Option<&str>, auto: Option<SourceSize>, ratio: Option<f32>, vp: &ViewportCtx) -> Option<(f32, &'a str)> {
    let size = eval_sizes(sizes, auto, vp);
    let mut best = None;
    for c in candidates {
        let density = match c.descriptor {
            SrcsetDescriptor::Density(d) => d,
            SrcsetDescriptor::Width(w, h) => w / size.width(h.map(|h| w / h).or(ratio)),
        };
        let better = best.is_none_or(|(prev, _)| {
            if prev < vp.dpi { density > prev } else { density >= vp.dpi && density < prev }
        });
        if better { best = Some((density, c.url.as_str())); }
    }
    // A zero-width slot gives an infinite density: the picture shows at no size.
    best.map(|(d, url)| (d.max(1e-3), url))
}

/// The image a `<link rel=preload as=image>` fetches: the `imagesrcset` candidate its
/// `imagesizes` selects, with `href` standing for `src`, or `href` alone.
pub(crate) fn resolve_preload_source(dom: &Dom, link: NodeId, base: &Url, vp: &ViewportCtx) -> Option<Url> {
    let el = dom.element_data(link)?;
    let href = el.attr("href").filter(|s| !s.trim().is_empty());
    let mut candidates = el.attr("imagesrcset").map(parse_srcset).unwrap_or_default();
    if let Some(href) = href.filter(|_| candidates.iter().all(|c| matches!(c.descriptor, SrcsetDescriptor::Density(d) if d != 1.))) {
        candidates.push(SrcsetCandidate { url: href.to_owned(), descriptor: SrcsetDescriptor::Density(1.) });
    }
    let (_, raw) = choose(&candidates, el.attr("imagesizes"), None, None, vp)?;
    Url::parse_with_base(raw.trim_matches(html_space), base).ok()
}

/// The URL an `<img>` (or its `<picture>`'s `<source>`) selects and the density of that
/// candidate: the picture's natural size divided by it is the image's (HTML §4.8.4.3.7), so a
/// 100×50 picture chosen at `0.5x` is 200×100. `src` alone is `1x`.
/// `auto` is the slot `sizes=auto` stands for, when the image allows it and is rendered.
pub(crate) fn resolve_img_source(dom: &Dom, img: NodeId, base: &Url, auto: Option<SourceSize>, vp: &ViewportCtx) -> Option<(Url, f32)> {
    let el = dom.element_data(img)?;
    let resolve = |raw: &str| {
        let url = Url::parse_with_base(raw.trim_matches(html_space), base).ok()?;
        (!(matches!(url.scheme(), "http" | "https") && Url::contains_dangling_markup(raw))).then_some(url)
    };
    if let Some(p) = dom.parent(img).filter(|&p| dom.is_element(p, Namespace::Html, "picture")) {
        for n in dom.children(p).take_while(|&n| n != img) {
            let Some(source) = dom.element_data(n).filter(|e| e.is_html("source")) else { continue };
            if source.attr("type").is_some_and(|s| !s.trim().is_empty() && !supports_image_mime(s))
                || source.attr("media").is_some_and(|s| !s.trim().is_empty() && !parse_media_query_list(&tokenize(s)).matches(vp)) { continue; }
            let candidates = source.attr("srcset").map(parse_srcset).unwrap_or_default();
            // A source's own dimension attributes stand for the picture's shape, and its
            // missing `sizes` is the image's.
            let shape = if source.attr("width").is_some() || source.attr("height").is_some() { n } else { img };
            let sizes = source.attr("sizes").or_else(|| el.attr("sizes"));
            if let Some((density, raw)) = choose(&candidates, sizes, auto, attr_ratio(dom, shape), vp) {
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
    let (density, raw) = choose(&candidates, el.attr("sizes"), auto, attr_ratio(dom, img), vp)?;
    resolve(raw).map(|u| (u, density))
}
