#![forbid(unsafe_code)]
//! Images named by CSS values rather than by an element: the density an `image-set()` option
//! gives its picture (a `0.5x` picture shows at twice its natural size, CSS Images 4 §2.2), an
//! element or pseudo-element whose `content` is an image, and a `list-style-image` marker.
//!
//! The cascade keeps the computed text of these values (`StyleExt::extra`), so they are read
//! back here with the CSS tokenizer. Cost: linear in the value's length, once per styled box
//! that has such a value.

use super::{ImageState, Pictures};
use makepad_web_css::{BackgroundImage, BgPicture};
use makepad_web_types::PictureRef;
use makepad_web_css::tokenizer::{tokenize, Token};
use makepad_web_css::{BoxStyle, ComputedStyle, PropId};
use makepad_web_types::{Color, ImageHandle, Size, SvgHandle};

/// `size` divided by a picture's `density` (`dppx`): what it shows at, CSS pixels.
pub(crate) fn scale_by_density(size: Size, density: f32) -> Size {
    if density > 0.0 && density != 1.0 {
        Size::new(size.width / density, size.height / density)
    } else {
        size
    }
}

/// The natural size of a replaced box under `object-view-box` (CSS Images 5 §3): the size of
/// the view box its insets cut out of the picture's `natural` size, when that is not empty.
/// The used style then carries the insets resolved to pixels, so paint recovers the picture's
/// own size from the box's (`natural = view + left + right` on each axis). A view box that does
/// not apply is used as `none`.
pub(crate) fn apply_view_box(bs: &mut BoxStyle, natural: Option<Size>) -> Option<Size> {
    let applied = natural.and_then(|natural| {
        let makepad_web_css::ObjectViewBox::Inset { edges: [t, r, b, l] } = bs.object_view_box() else { return None };
        let px = [t.resolve(natural.height), r.resolve(natural.width), b.resolve(natural.height), l.resolve(natural.width)];
        let (w, h) = (natural.width - px[3] - px[1], natural.height - px[0] - px[2]);
        (natural.width > 0.0 && natural.height > 0.0 && w > 0.0 && h > 0.0).then_some((Size::new(w, h), px))
    });
    let used = applied.map(|(_, [t, r, b, l])| format!("inset({t}px {r}px {b}px {l}px)"));
    if let Some(ext) = bs.ext.as_mut().filter(|e| e.extra(PropId::ObjectViewBox).is_some()) {
        ext.set_extra(PropId::ObjectViewBox, used);
    }
    applied.map(|(size, _)| size)
}

/// An image a CSS value selects: its URL as written and its density.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ImageSource {
    pub url: String,
    pub density: f32,
}

/// Splits `tokens` at the commas outside any function or parentheses.
fn split_top_commas(tokens: &[Token]) -> Vec<&[Token]> {
    let (mut out, mut depth, mut start) = (Vec::new(), 0usize, 0usize);
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Function(_) | Token::LeftParen => depth += 1,
            Token::RightParen => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                out.push(&tokens[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&tokens[start..]);
    out
}

/// Splits `tokens` into whitespace-separated components, keeping each function whole.
fn components(tokens: &[Token]) -> Vec<&[Token]> {
    let (mut out, mut depth, mut start) = (Vec::new(), 0usize, None::<usize>);
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Whitespace if depth == 0 => {
                if let Some(s) = start.take() {
                    out.push(&tokens[s..i]);
                }
            }
            _ => {
                start.get_or_insert(i);
                match t {
                    Token::Function(_) | Token::LeftParen => depth += 1,
                    Token::RightParen => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
        }
    }
    if let Some(s) = start {
        out.push(&tokens[s..]);
    }
    out
}

/// The function a component is, and the tokens between its parentheses.
fn function(c: &[Token]) -> Option<(&str, &[Token])> {
    match c {
        [Token::Function(name), inner @ .., Token::RightParen] => Some((name.as_str(), inner)),
        _ => None,
    }
}

/// A `url(...)` (either form) or a bare string.
fn url_of(c: &[Token]) -> Option<String> {
    match c {
        [Token::Url(u)] | [Token::String(u)] => Some(u.to_string()),
        _ => match function(c)? {
            (name, inner) if name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src") => {
                inner.iter().find_map(|t| if let Token::String(s) = t { Some(s.to_string()) } else { None })
            }
            _ => None,
        },
    }
}

/// A `<resolution>` in `dppx`.
fn resolution(c: &[Token]) -> Option<f32> {
    let [Token::Dimension { value, unit, .. }] = c else { return None };
    let k = match unit.to_ascii_lowercase().as_str() {
        "x" | "dppx" => 1.0,
        "dpi" => 1.0 / 96.0,
        "dpcm" => 2.54 / 96.0,
        _ => return None,
    };
    Some(value * k)
}

/// Whether an `image-set()` `type()` names a format pictures are decoded from.
fn supported_type(inner: &[Token]) -> bool {
    inner.iter().find_map(|t| if let Token::String(s) = t { Some(s.as_str()) } else { None })
        .is_some_and(crate::picture_src::supports_image_mime)
}

/// The option `image-set(...)` picks for a 1 dppx display (the smallest density of at least 1,
/// else the largest below it), the way the cascade picks it, as an image source.
fn image_set(inner: &[Token]) -> Option<ImageSource> {
    let mut best: Option<(f32, Option<String>)> = None;
    for option in split_top_commas(inner) {
        let comps = components(option);
        let Some((image, rest)) = comps.split_first() else { continue };
        let (mut density, mut type_ok) = (1.0, true);
        for c in rest {
            if let Some((_, args)) = function(c).filter(|(n, _)| n.eq_ignore_ascii_case("type")) {
                type_ok = supported_type(args);
            } else if let Some(r) = resolution(c) {
                density = r;
            }
        }
        if !type_ok || !(density > 0.0 && density.is_finite()) {
            continue;
        }
        let take = match &best {
            None => true,
            Some((b, _)) if *b >= 1.0 => density >= 1.0 && density < *b,
            Some((b, _)) => density >= 1.0 || density > *b,
        };
        if take {
            best = Some((density, url_of(image)));
        }
    }
    let (density, url) = best?;
    Some(ImageSource { url: url?, density })
}

/// The image one layer of a computed image value names: `url(...)` at 1x, or the option of an
/// `image-set()` (also inside `image()` or `light-dark()`'s light branch) with its density.
fn layer_source(layer: &[Token]) -> Option<ImageSource> {
    let comps = components(layer);
    let [c] = comps.as_slice() else { return None };
    // A bare string is an image only as an `image-set()` or `image()` option; as a layer of its
    // own it is text (`content: "x"`).
    if matches!(c, [Token::String(_)]) {
        return None;
    }
    if let Some(url) = url_of(c) {
        return Some(ImageSource { url, density: 1.0 });
    }
    let (name, inner) = function(c)?;
    match name.to_ascii_lowercase().as_str() {
        "image-set" | "-webkit-image-set" => image_set(inner),
        "light-dark" => layer_source(split_top_commas(inner).first()?),
        _ => None,
    }
}

/// Each layer of a computed `background-image` / `mask-image` / `content` / `list-style-image`
/// value: the image it names, if a single URL picture.
pub(crate) fn image_list_sources(css: &str) -> Vec<Option<ImageSource>> {
    let tokens = tokenize(css);
    split_top_commas(&tokens).into_iter().map(layer_source).collect()
}

/// One layer of an `image()` value (CSS Images 4 §2.4): its image sources in order and the
/// colour it falls back to when none of them loads.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ImageFallback {
    pub urls: Vec<String>,
    pub color: Option<Color>,
}

fn image_fallback(layer: &[Token]) -> Option<ImageFallback> {
    let comps = components(layer);
    let [c] = comps.as_slice() else { return None };
    let (_, inner) = function(c).filter(|(n, _)| n.eq_ignore_ascii_case("image"))?;
    let mut out = ImageFallback { urls: Vec::new(), color: None };
    for part in split_top_commas(inner) {
        let comps = components(part);
        // Image tags (`ltr`/`rtl`) lead the first source.
        let comps: Vec<_> = comps.into_iter().filter(|c| !matches!(c, [Token::Ident(i)] if i.eq_ignore_ascii_case("ltr") || i.eq_ignore_ascii_case("rtl"))).collect();
        let [c] = comps.as_slice() else { return None };
        if let Some(url) = url_of(c) {
            out.urls.push(url);
        } else {
            out.color = Some(makepad_web_css::parse_color(c, Color::BLACK)?);
        }
    }
    Some(out)
}

/// Each background layer's `image()` sources, when its computed value has one.
pub(crate) fn background_fallbacks(bs: &BoxStyle) -> Option<Vec<Option<ImageFallback>>> {
    let css = bs.ext.as_deref()?.extra(PropId::BackgroundImage)?;
    if !css.to_ascii_lowercase().contains("image(") {
        return None;
    }
    let tokens = tokenize(css);
    Some(split_top_commas(&tokens).into_iter().map(image_fallback).collect())
}

/// The density of each background layer, when its computed value has an `image-set()`.
pub(crate) fn background_densities(bs: &BoxStyle) -> Option<Vec<f32>> {
    let css = bs.ext.as_deref()?.extra(PropId::BackgroundImage)?;
    if !css.to_ascii_lowercase().contains("image-set(") {
        return None;
    }
    Some(image_list_sources(css).into_iter().map(|s| s.map_or(1.0, |s| s.density)).collect())
}

/// The image `content` replaces a box's contents with (`content: image-set(...)`).
pub(crate) fn content_image(bs: &BoxStyle) -> Option<ImageSource> {
    let css = bs.ext.as_deref()?.extra(PropId::Content)?;
    let mut layers = image_list_sources(css);
    if layers.len() != 1 {
        return None;
    }
    layers.pop()?
}

/// What a box replaced by a CSS image shows: the picture and its size at its density.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CssImage {
    Raster(ImageHandle, Size),
    Svg(SvgHandle, Size),
    /// Still loading: a box with no size yet.
    Pending,
}

/// The picture `source` names, from the table of CSS-named pictures, at its density. `None`
/// when it failed or was never asked for.
pub(crate) fn css_image(pictures: &Pictures, source: &ImageSource, style: &ComputedStyle) -> Option<CssImage> {
    let idx = *pictures.background_urls.get(&source.url)?;
    match *pictures.states.get(idx)? {
        ImageState::Raster { handle, size } => {
            let (handle, size) = pictures.raster_for(idx, handle, size, style);
            Some(CssImage::Raster(handle, scale_by_density(size, source.density)))
        }
        ImageState::Svg { handle, size, .. } => Some(CssImage::Svg(handle, scale_by_density(size, source.density))),
        ImageState::Pending => Some(CssImage::Pending),
        ImageState::Failed => None,
    }
}

/// The marker picture of a list item whose computed `list-style-image` is `css` (`url(...)` or
/// `image-set(...)`): the picture at its density, ready to be laid out as an inline replaced
/// box at the start of the item (`inside`) or as its outside marker. `None` for `none`, a
/// picture that failed, or one not yet asked for (the marker then falls back to
/// `list-style-type`, CSS Lists 3 §3.2).
pub(crate) fn materialize_list_style_image(pictures: &Pictures, css: &str, item: &ComputedStyle) -> Option<CssImage> {
    let mut layers = image_list_sources(css);
    if layers.len() != 1 {
        return None;
    }
    css_image(pictures, &layers.pop()??, item)
}

impl Pictures {
    /// The picture that is the marker of a list item: the `content` of its `::marker` when that
    /// has one (`own`), else its `list-style-image`.
    pub(super) fn marker_image(&self, item: &ComputedStyle, own: Option<&ComputedStyle>) -> Option<CssImage> {
        match own {
            Some(marker) => css_image(self, &content_image(&marker.box_style)?, marker),
            None => materialize_list_style_image(self, super::carousel::list_style_image(item)?, item),
        }
    }

    /// The marker picture of an `outside` list item at its density, once it has loaded; an
    /// `inside` one is an inline box of the item's contents instead.
    pub(super) fn marker_picture(&self, item: &ComputedStyle, own: Option<&ComputedStyle>) -> Option<BgPicture> {
        let position = item.inherited.ext.as_deref().and_then(|e| e.extra(PropId::ListStylePosition));
        if position == Some("inside") {
            return None;
        }
        let (picture, natural) = match self.marker_image(item, own)? {
            CssImage::Raster(handle, size) => (PictureRef::Image(handle), size),
            CssImage::Svg(handle, size) => (PictureRef::Svg(handle), size),
            CssImage::Pending => return None,
        };
        Some(BgPicture { picture, natural })
    }

    /// `image(a, b, color)` layers show their first source that loads; while one before it is
    /// still loading, nothing; when none loads, their colour as a solid image.
    pub(super) fn resolve_image_fallbacks(&self, bs: &mut makepad_web_css::BoxStyle, style: &ComputedStyle) {
        let Some(fallbacks) = background_fallbacks(&style.box_style) else { return };
        for (i, fallback) in fallbacks.into_iter().enumerate() {
            let Some(fallback) = fallback.filter(|f| f.urls.len() > 1 || f.color.is_some()) else { continue };
            if i >= bs.paint.background_images.len() { break; }
            let mut chosen = None;
            let mut pending = false;
            for url in &fallback.urls {
                match self.background_urls.get(url).and_then(|&idx| self.states.get(idx).map(|s| (idx, *s))) {
                    Some((idx, ImageState::Raster { handle, size })) => {
                        let (handle, size) = self.raster_for(idx, handle, size, style);
                        chosen = Some((url, BgPicture { picture: PictureRef::Image(handle), natural: size }));
                    }
                    Some((_, ImageState::Svg { handle, size, .. })) => chosen = Some((url, BgPicture { picture: PictureRef::Svg(handle), natural: size })),
                    Some((_, ImageState::Pending)) | None => pending = true,
                    Some((_, ImageState::Failed)) => continue,
                }
                break;
            }
            let layers = bs.paint.background_images.len();
            if bs.paint.background_pictures.len() < layers {
                bs.paint_mut().background_pictures.resize(layers, None);
            }
            if let Some((url, picture)) = chosen {
                bs.paint_mut().background_images[i] = BackgroundImage::Url(url.clone());
                bs.paint_mut().background_pictures[i] = Some(picture);
            } else if !pending {
                bs.paint_mut().background_pictures[i] = None;
                bs.paint_mut().background_images[i] = match fallback.color {
                    Some(color) => BackgroundImage::Gradient(makepad_web_css::Gradient {
                        shape: makepad_web_css::GradientShape::Linear { angle_deg: 180.0 },
                        repeating: false,
                        stops: vec![makepad_web_css::GradientStopSpec { color, pos: None, hint: None }],
                    }),
                    None => BackgroundImage::None,
                };
            }
        }
    }
}

/// The scheme of a mask layer that names a `<mask>` element of a fetched SVG document:
/// `makepad-svg-handle:<handle>#<id>`, read by paint's SVG mask bridge.
pub(crate) const SVG_HANDLE_URL: &str = "makepad-svg-handle:";

/// Whether SVG markup `text` has a `<tag>` element (`tag` lowercase) whose `id` is `id`.
pub(crate) fn svg_has_element(text: &str, tag: &str, id: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let open = format!("<{tag}");
    let mut at = 0;
    while let Some(start) = lower[at..].find(&open).map(|i| i + at) {
        let end = lower[start..].find('>').map_or(lower.len(), |i| i + start);
        let tag = &text[start..end];
        at = end;
        if !tag[open.len()..].starts_with(|c: char| c.is_ascii_whitespace()) {
            continue;
        }
        if [format!("id=\"{id}\""), format!("id='{id}'")].iter().any(|attr| tag.contains(attr.as_str())) {
            return true;
        }
    }
    false
}

/// Bytes kept as they are in a `data:` URL; every other byte is percent-encoded, so the URL
/// holds no quote, bracket, `#` or markup character.
pub(crate) fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3 / 2);
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/' | b'=' | b':' | b';' | b',') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Each `url()` in `css` that names an element of another document (`doc.svg#id`, not a
/// `data:` URL): its byte range in `css` and its unquoted value.
fn document_refs(css: &str) -> Vec<(usize, usize, &str)> {
    let lower = css.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(open) = lower[at..].find("url(").map(|i| i + at + 4) {
        let Some(end) = crate::page::css_urls::call_end(css, open) else { break };
        let close = end - 1;
        at = end;
        let value = css[open..close].trim().trim_matches(|c| c == '"' || c == '\'').trim();
        let remote = value.split_once('#').is_some_and(|(doc, id)| !doc.trim().is_empty() && !id.is_empty());
        if remote && !value.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("data:")) && !value.starts_with(SVG_HANDLE_URL) {
            out.push((open, close, value));
        }
    }
    out
}

/// The picture a `border-image-source` names, unless it is a gradient.
fn border_image_source(bs: &BoxStyle) -> Option<ImageSource> {
    let mut layers = image_list_sources(bs.ext.as_deref()?.extra(PropId::BorderImageSource)?);
    layers.pop()?.filter(|s| layers.is_empty() && !s.url.starts_with(PICTURE_URL))
}

/// The scheme of a `border-image-source` whose picture has loaded, read by paint:
/// `makepad-picture:<i|s>:<handle>:<width>:<height>:<density>`, a zero side where an SVG has no
/// natural size.
const PICTURE_URL: &str = "makepad-picture:";

/// The URLs `bs` names outside its image layers, fetched like pictures: a `border-image-source`,
/// and the other SVG documents whose elements a `clip-path` or `filter` `url(doc.svg#id)` names.
pub(crate) fn remote_document_urls(bs: &BoxStyle) -> Vec<String> {
    let mut urls: Vec<String> = remote_clip_url(bs).map(str::to_owned).into_iter().collect();
    urls.extend(border_image_source(bs).map(|s| s.url));
    if let Some(css) = bs.ext.as_deref().and_then(|e| e.filter_css.as_deref()) {
        urls.extend(document_refs(css).into_iter().map(|(_, _, v)| v.to_owned()));
    }
    urls
}

/// The URL of a `clip-path: url(doc.svg#id)` that names an element of another document.
pub(crate) fn remote_clip_url(bs: &BoxStyle) -> Option<&str> {
    let css = bs.ext.as_deref()?.extra(PropId::ClipPath)?.trim();
    let url = css.strip_prefix("url(")?.strip_suffix(')')?.trim().trim_matches(|c| c == '"' || c == '\'');
    let (doc, id) = url.split_once('#')?;
    (!doc.trim().is_empty() && !id.is_empty() && !url.starts_with(SVG_HANDLE_URL)).then_some(url)
}

impl Pictures {
    /// A `filter: url(doc.svg#f)` whose document has arrived names it as a `data:` URL, which
    /// the SVG filter engine parses (Filter Effects 1 §5: a filter may live in another document).
    pub(super) fn resolve_remote_svg_filter(&self, bs: &mut BoxStyle) {
        let Some(css) = bs.ext.as_deref().and_then(|e| e.filter_css.clone()) else { return };
        let refs = document_refs(&css);
        if refs.is_empty() {
            return;
        }
        let (mut out, mut last) = (String::with_capacity(css.len()), 0);
        for (open, close, value) in refs {
            let Some((_, id)) = value.split_once('#') else { continue };
            let Some(&idx) = self.background_urls.get(value) else { continue };
            let (Some(ImageState::Svg { .. }), Some(text)) = (self.states.get(idx), self.svg_text.get(&idx)) else { continue };
            out.push_str(&css[last..open]);
            out.push_str(&format!("data:image/svg+xml,{}#{id}", percent_encode(text)));
            last = close;
        }
        if last == 0 {
            return;
        }
        out.push_str(&css[last..]);
        if let Some(ext) = bs.ext.as_deref_mut() {
            ext.filter_css = Some(out);
        }
    }

    /// Names a loaded `border-image-source` picture by its handle and natural size. A pending
    /// or broken one keeps its URL, and the box its border styles.
    fn resolve_border_image(&self, bs: &mut BoxStyle) {
        let Some(source) = border_image_source(bs) else { return };
        let Some(&idx) = self.background_urls.get(&source.url) else { return };
        let value = match self.states.get(idx) {
            Some(ImageState::Raster { handle, size }) => format!("i:{}:{}:{}:{}", handle.0, size.width, size.height, source.density),
            Some(ImageState::Svg { handle, intrinsic, .. }) => {
                let side = |v: Option<f32>| v.unwrap_or(0.0);
                format!("s:{}:{}:{}:1", handle.0, side(intrinsic.abs_w), side(intrinsic.abs_h))
            }
            _ => return,
        };
        if let Some(ext) = bs.ext.as_deref_mut() {
            ext.set_extra(PropId::BorderImageSource, Some(format!("url(\"{PICTURE_URL}{value}\")")));
        }
    }

    /// A `clip-path: url(doc.svg#c)` whose fetched document has a `<clipPath id="c">` is
    /// rewritten to that document's handle and the id, which paint's SVG clip bridge reads.
    pub(super) fn resolve_remote_svg_clip(&self, bs: &mut BoxStyle) {
        self.resolve_border_image(bs);
        let Some(url) = remote_clip_url(bs).map(str::to_owned) else { return };
        let Some((_, id)) = url.split_once('#') else { return };
        let Some(&idx) = self.background_urls.get(url.as_str()) else { return };
        let Some(ImageState::Svg { handle, .. }) = self.states.get(idx) else { return };
        if !self.svg_text.get(&idx).is_some_and(|text| svg_has_element(text, "clippath", id)) {
            return;
        }
        if let Some(ext) = bs.ext.as_deref_mut() {
            ext.set_extra(PropId::ClipPath, Some(format!("url({SVG_HANDLE_URL}{}#{id})", handle.0)));
        }
    }

    /// A mask layer `url(doc.svg#m)` whose fetched document has a `<mask id="m">` names that
    /// element (CSS Masking 1 §6.1), not the document as a picture: it is rewritten to the
    /// document's handle and the id.
    pub(super) fn resolve_remote_svg_masks(&self, mask: &mut makepad_web_css::MaskStyle) {
        for (i, image) in mask.images.iter_mut().enumerate() {
            let BackgroundImage::Url(url) = image else { continue };
            let Some((_, id)) = url.split_once('#').filter(|(doc, id)| !doc.trim().is_empty() && !id.is_empty()) else { continue };
            let Some(&idx) = self.background_urls.get(url.as_str()) else { continue };
            let Some(ImageState::Svg { handle, .. }) = self.states.get(idx) else { continue };
            if !self.svg_text.get(&idx).is_some_and(|text| svg_has_element(text, "mask", id)) {
                continue;
            }
            *image = BackgroundImage::Url(format!("{SVG_HANDLE_URL}{}#{id}", handle.0));
            if let Some(picture) = mask.pictures.get_mut(i) {
                *picture = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_set_options_pick_by_density_and_type() {
        let s = |css: &str| image_list_sources(css);
        assert_eq!(s(r#"image-set(url("a.png") 0.5dppx)"#), vec![Some(ImageSource { url: "a.png".into(), density: 0.5 })]);
        assert_eq!(
            s(r#"image-set(url("a.png") 1dppx, url("b.png") 2dppx), url("c.png"), linear-gradient(red, blue)"#),
            vec![Some(ImageSource { url: "a.png".into(), density: 1.0 }), Some(ImageSource { url: "c.png".into(), density: 1.0 }), None]
        );
        assert_eq!(s(r#"image-set("a.png" 192dpi type("image/png"), url("b.png") 3x type("image/x-unknown"))"#),
            vec![Some(ImageSource { url: "a.png".into(), density: 2.0 })]);
        assert_eq!(scale_by_density(Size::new(100.0, 50.0), 0.5), Size::new(200.0, 100.0));
        let tokens = tokenize(r#"image("a.svg", url("b.png"), rgb(0, 128, 0)), url("c.png")"#);
        let layers: Vec<_> = split_top_commas(&tokens).into_iter().map(image_fallback).collect();
        assert_eq!(layers, vec![Some(ImageFallback { urls: vec!["a.svg".into(), "b.png".into()], color: Some(Color::rgb(0, 128, 0)) }), None]);
    }

    fn style_with(orientation: Option<&str>, content: Option<&str>) -> ComputedStyle {
        let mut style = ComputedStyle::default();
        if let Some(o) = orientation {
            let mut ext = makepad_web_css::style_ext::InheritedExt::default();
            ext.set_extra(PropId::ImageOrientation, Some(o.into()));
            std::sync::Arc::make_mut(&mut style.inherited).ext = Some(std::sync::Arc::new(ext));
        }
        if let Some(c) = content {
            let mut ext = makepad_web_css::style_ext::StyleExt::default();
            ext.set_extra(PropId::Content, Some(c.into()));
            style.box_style.ext = Some(Box::new(ext));
        }
        style
    }

    fn pictures_with(url: &str, state: ImageState) -> Pictures {
        let mut pictures = Pictures::default();
        pictures.states.push(state);
        pictures.background_urls.insert(url.into(), 0);
        pictures
    }

    #[test]
    fn first_letter_background_layers_resolve_like_the_blocks() {
        let pictures = pictures_with("l.png", ImageState::Raster { handle: ImageHandle(4), size: Size::new(10.0, 6.0) });
        let mut letter = ComputedStyle::default();
        letter.box_style.paint_mut().background_images = vec![BackgroundImage::Url("l.png".into())];
        let mut block = ComputedStyle::default();
        block.box_style.first_letter = Some(std::sync::Arc::new(letter));
        let used = pictures.used_style(&block);
        let letter = used.box_style.first_letter.expect("the block keeps its ::first-letter style");
        assert_eq!(letter.box_style.paint.background_pictures, vec![Some(BgPicture { picture: PictureRef::Image(ImageHandle(4)), natural: Size::new(10.0, 6.0) })],
            "a ::first-letter background url() gets the decoded picture");
    }

    #[test]
    fn list_style_image_image_set_populates_style_ext_marker_picture() {
        use std::sync::Arc;
        let (handle, natural) = (ImageHandle(3), Size::new(80.0, 40.0));
        let pictures = pictures_with("m.png", ImageState::Raster { handle, size: natural });
        let mut item = ComputedStyle::default();
        item.box_style.display = makepad_web_css::Display::ListItem;
        let mut ext = makepad_web_css::style_ext::InheritedExt::default();
        ext.set_extra(PropId::ListStyleImage, Some(r#"image-set(url("m.png") 2x)"#.into()));
        Arc::make_mut(&mut item.inherited).ext = Some(Arc::new(ext));
        let marker = pictures.used_style(&item).box_style.ext.and_then(|e| e.marker_picture);
        assert_eq!(marker, Some(BgPicture { picture: PictureRef::Image(handle), natural: Size::new(40.0, 20.0) }),
            "an outside marker's picture, at its 2x density, for the marker painter");
        // `::first-line` background layers resolve like the block's.
        let mut line = ComputedStyle::default();
        line.box_style.paint_mut().background_images = vec![BackgroundImage::Url("m.png".into())];
        let mut block = ComputedStyle::default();
        block.box_style.ext = Some(Box::new(makepad_web_css::style_ext::StyleExt { first_line: Some(Arc::new(line)), ..Default::default() }));
        let line = pictures.used_style(&block).box_style.ext.and_then(|e| e.first_line).expect("the block keeps its ::first-line style");
        assert_eq!(line.box_style.paint.background_pictures, vec![Some(BgPicture { picture: PictureRef::Image(handle), natural })]);
        // An inside marker's picture is an inline replaced box at the start of the item, in place of its text marker.
        let mut page = crate::PageSession::new(Size::new(400., 300.), crate::RuntimeConfig { enable_js: false, ..Default::default() });
        let html = "<style>body{margin:0}ul{margin:0;padding:0}li{list-style-position:inside;list-style-image:image-set(url(m.png) 2x)}\
            #n::marker,#o::marker{content:none}#o,#q{list-style-position:outside}#p::marker,#q::marker{content:url(m.png)}</style>\
            <ul><li id=i>x</li><li id=n>y</li><li id=o>z</li><li id=p>x</li><li id=q>x</li></ul>";
        page.handle_command(makepad_web_types::PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut makepad_web_types::FixedTextMeasurer);
        let index = *page.host.page.pictures.background_urls.get("m.png").expect("the marker picture is requested");
        page.host.page.pictures.states[index] = ImageState::Raster { handle, size: natural };
        page.host.dirty.style = true;
        page.host.ensure_layout_for_js();
        let li = page.host.page.dom.get_element_by_id(page.host.page.doc, "i").expect("the item");
        let tree = page.paint_tree();
        let item = tree.find(super::super::layout_id(li)).expect("the item's box");
        assert!(item.marker().is_none(), "the picture replaces the text marker");
        assert!(item.style.box_style.ext.as_deref().and_then(|e| e.marker_picture.as_ref()).is_none(),
            "an inside item has no outside marker picture to paint twice");
        let mut images = tree.nodes.iter().filter(|n| n.intrinsic_size() == Some(Size::new(40.0, 20.0)));
        let image = images.next().expect("the marker picture's box");
        assert_eq!((image.border_box.x, image.border_box.width, image.border_box.height), (0.0, 40.0, 20.0), "it starts the line at its density's size");
        assert!(images.next().is_none(), "`::marker` with `content: none` shows no inside picture");
        for id in ["n", "o"] {
            let none = page.host.page.dom.get_element_by_id(page.host.page.doc, id).expect("a suppressed item");
            let none = tree.find(super::super::layout_id(none)).expect("the suppressed item's box");
            assert!(none.marker().is_none() && none.style.box_style.ext.as_deref().and_then(|e| e.marker_picture.as_ref()).is_none(),
                "nor any marker or outside picture ({id})");
        }
        // A picture as the `content` of `::marker` takes the place of both.
        let boxed = |id: &str| tree.index_of(super::super::layout_id(page.host.page.dom.get_element_by_id(page.host.page.doc, id).expect("an item"))).expect("its box");
        let own: Vec<_> = tree.nodes.iter().filter(|n| n.intrinsic_size() == Some(natural)).collect();
        assert_eq!(own.iter().map(|n| (n.parent, n.border_box.x)).collect::<Vec<_>>(), [(Some(boxed("p")), 0.0)], "inside, it starts the line");
        let (picture, at) = tree.nodes[boxed("q")].marker_image().expect("outside, it is beside the item");
        assert_eq!((picture, at.width, at.height, at.right() <= 0.0), (PictureRef::Image(handle), 80.0, 40.0, true));
    }

    #[test]
    fn srcset_and_image_set_density_scales_intrinsic_size_and_content_marker() {
        let raster = ImageState::Raster { handle: ImageHandle(3), size: Size::new(80.0, 40.0) };
        let pictures = pictures_with("m.png", raster);
        let item = style_with(None, None);
        assert_eq!(materialize_list_style_image(&pictures, r#"image-set(url("m.png") 2x)"#, &item),
            Some(CssImage::Raster(ImageHandle(3), Size::new(40.0, 20.0))), "a 2x marker shows at half its natural size");
        assert_eq!(materialize_list_style_image(&pictures, r#"url("m.png")"#, &item),
            Some(CssImage::Raster(ImageHandle(3), Size::new(80.0, 40.0))), "a plain url() marker is 1x");
        assert_eq!(materialize_list_style_image(&pictures, "none", &item), None, "none falls back to list-style-type");
        assert_eq!(materialize_list_style_image(&pictures, r#"url("other.png")"#, &item), None, "a picture never asked for has no marker");
        assert_eq!(materialize_list_style_image(&pictures_with("m.png", ImageState::Pending), r#"url("m.png")"#, &item),
            Some(CssImage::Pending), "a loading marker has no size yet");

        let replaced = style_with(None, Some(r#"image-set(url("m.png") 0.5x, url("small.png") 0.25x)"#));
        let source = content_image(&replaced.box_style).expect("content: image-set() names one picture");
        assert_eq!(source, ImageSource { url: "m.png".into(), density: 0.5 }, "with no option at or above 1x, the densest one below it");
        assert_eq!(css_image(&pictures, &source, &replaced), Some(CssImage::Raster(ImageHandle(3), Size::new(160.0, 80.0))),
            "content: image-set() at 0.5x doubles the picture's size");
        assert_eq!(content_image(&style_with(None, Some(r#""text""#)).box_style), None, "string content replaces nothing");

        let mut srcset = Pictures::default();
        let img = makepad_web_dom::NodeId(std::num::NonZeroU32::new(5).unwrap());
        srcset.set_density(img, 2.0);
        assert_eq!(srcset.density_scaled(img, Size::new(80.0, 40.0)), Size::new(40.0, 20.0), "a 2x srcset candidate halves the natural size");
        srcset.set_density(img, 1.0);
        assert_eq!(srcset.density_scaled(img, Size::new(80.0, 40.0)), Size::new(80.0, 40.0), "choosing a 1x candidate clears it");
    }

    #[test]
    fn image_orientation_none_swaps_dimensions_and_unorients_pixels() {
        // Stored 3x1 picture with EXIF 6 (turned a quarter right): decoded upright it is 1x3.
        let stored: Vec<u8> = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]].concat();
        let turned = makepad_image_decode::apply_exif_orientation(
            makepad_image_decode::Decoded { width: 3, height: 1, frames: vec![stored.clone()], ..Default::default() }, 6);
        assert_eq!((turned.width, turned.height), (1, 3));
        let mut pictures = pictures_with("p.png", ImageState::Raster { handle: ImageHandle(1), size: Size::new(1.0, 3.0) });
        pictures.exif.insert(0, 6);
        let from_image = style_with(None, None);
        let none = style_with(Some("none"), None);
        let source = ImageSource { url: "p.png".into(), density: 1.0 };
        assert_eq!(css_image(&pictures, &source, &none), Some(CssImage::Raster(ImageHandle(1), Size::new(1.0, 3.0))),
            "until the unturned pixels are uploaded, the upright picture stands in");
        // What `WebHost::upload_unoriented_pictures` uploads: the upright pixels turned back.
        let back = makepad_image_decode::apply_exif_orientation(turned, makepad_image_decode::inverse_exif_orientation(6));
        assert_eq!((back.width, back.height, &back.frames[0]), (3, 1, &stored), "unorienting restores the stored pixels");
        pictures.unoriented.insert(0, ImageHandle(2));
        assert_eq!(css_image(&pictures, &source, &none), Some(CssImage::Raster(ImageHandle(2), Size::new(3.0, 1.0))),
            "image-orientation: none shows the stored pixels at their stored size");
        assert_eq!(css_image(&pictures, &source, &from_image), Some(CssImage::Raster(ImageHandle(1), Size::new(1.0, 3.0))),
            "from-image keeps the upright picture");
        pictures.exif.insert(0, 3);
        assert_eq!(pictures.raster_for(0, ImageHandle(1), Size::new(1.0, 3.0), &none), (ImageHandle(2), Size::new(1.0, 3.0)),
            "a half turn keeps the axes");
    }
}
