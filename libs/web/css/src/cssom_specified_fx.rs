#![forbid(unsafe_code)]
//! Specified-value canonical serialization for `<image>` lists and `clip-path`
//! shapes (split out from `cssom_specified.rs` to keep every module compact).

use crate::calc_serialize::canonicalize_math_in_tokens;
use crate::color_serialize::serialize_specified_color;
use crate::shorthand::trim;
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_function, comp_ident, comma_items, split_commas, split_components};

pub(crate) fn ser_image_list(toks: &[Token]) -> Option<String> {
    let css = crate::gradient_serialize::ImageCss::specified();
    let mut changed = false;
    let layer = |p: &[Token]| {
        let lt = trim(p);
        if let Some(request) = crate::url_mod::parse_url_request(lt) {
            return Some(request.css());
        }
        let (name, args) = comp_function(lt)?;
        if name.eq_ignore_ascii_case("light-dark") {
            let parts = split_commas(args);
            let [light, dark] = parts.as_slice() else { return None };
            let branch = |p: &[Token]| {
                let pt = trim(p);
                ser_image_list(pt).unwrap_or_else(|| serialize(pt).trim().to_owned())
            };
            return Some(format!("light-dark({}, {})", branch(light), branch(dark)));
        }
        css.function(&name.to_ascii_lowercase(), args, 0)
    };
    let mut out = Vec::new();
    for part in comma_items(toks) {
        if let Some(s) = layer(part) {
            out.push(s);
            changed = true;
        } else {
            let lt = trim(part);
            out.push(canonicalize_math_in_tokens(lt).unwrap_or_else(|| serialize(lt)).trim().to_owned());
        }
    }
    changed.then(|| out.join(", "))
}

pub(crate) fn ser_image_fn(args: &[Token]) -> String {
    let items = comma_items(args).map(|p| {
        let pt = trim(p);
        if let Some(url) = crate::url_mod::url_value(pt) {
            format!("url(\"{url}\")")
        } else if let [Token::String(_)] = pt {
            format!("url({})", serialize(pt))
        } else {
            serialize_specified_color(pt).unwrap_or_else(|| serialize(pt).trim().to_owned())
        }
    }).collect::<Vec<_>>();
    format!("image({})", items.join(", "))
}

pub(crate) fn ser_clip_path(toks: &[Token]) -> Option<String> {
    crate::clip_shape::ser_clip_path_specified(toks)
}

/// A `background-position-x` / `-y` specified list: each layer a keyword, an offset, or an
/// edge keyword with its offset.
pub(crate) fn ser_position_axis(toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    for layer in comma_items(toks) {
        out.push(position_axis(&split_components(layer))?);
    }
    Some(out.join(", "))
}

pub(crate) fn position_axis(c: &[&[Token]]) -> Option<String> {
    let kw = |c: &[Token]| comp_ident(c).map(str::to_ascii_lowercase);
    match c {
        [a] => kw(a).or_else(|| crate::cssom_specified::ser_lp(a)),
        [a, b] => Some(format!("{} {}", kw(a)?, crate::cssom_specified::ser_lp(b)?)),
        _ => None,
    }
}

/// Pairs serialized `background-position-x` and `-y` layers into `<bg-position>` layers, or
/// `""` when the lists differ in length. An edge offset on one axis anchors a bare offset on
/// the other to its start edge, which keeps the pair a valid 3- or 4-value position.
pub(crate) fn pair_position_axes(x: &str, y: &str) -> String {
    let (tx, ty) = (crate::tokenizer::tokenize(x), crate::tokenizer::tokenize(y));
    let (lx, ly) = (split_commas(&tx), split_commas(&ty));
    if lx.len() != ly.len() || [&tx, &ty].iter().any(|t| crate::shorthand::is_css_wide_tokens(t)) {
        return String::new();
    }
    let bare = |c: &[&[Token]]| c.len() == 1 && comp_ident(c[0]).is_none();
    let layers: Vec<String> = lx.iter().zip(&ly).map(|(a, b)| {
        let (ca, cb) = (split_components(a), split_components(b));
        let (sa, sb) = (serialize(trim(a)), serialize(trim(b)));
        let (sa, sb) = (sa.trim(), sb.trim());
        if ca.len() == 2 && bare(&cb) {
            format!("{sa} top {sb}")
        } else if cb.len() == 2 && bare(&ca) {
            format!("left {sa} {sb}")
        } else {
            format!("{sa} {sb}")
        }
    }).collect();
    layers.join(", ")
}
