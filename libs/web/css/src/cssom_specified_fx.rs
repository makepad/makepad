#![forbid(unsafe_code)]
//! Specified-value canonical serialization for `<image>` lists and `clip-path`
//! shapes (split out from `cssom_specified.rs` to keep every module compact).

use crate::calc_serialize::canonicalize_math_in_tokens;
use crate::color_serialize::serialize_specified_color;
use crate::shorthand::trim;
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_function, comp_ident, split_commas, split_components};

pub(crate) fn ser_image_list(toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    let mut changed = false;
    for layer in split_commas(toks) {
        let lt = trim(layer);
        if let Some(request) = crate::url_mod::parse_url_request(lt) {
            out.push(request.css());
            changed = true;
            continue;
        }
        if let Some((name, args)) = comp_function(lt) {
            let lname = name.to_ascii_lowercase();
            if matches!(lname.as_str(), "image-set" | "-webkit-image-set") {
                if let Some(s) = crate::extra_props::serialize_image_set_specified(args) {
                    out.push(s); changed = true; continue;
                }
            }
            if lname == "image" {
                let parts = split_commas(args);
                let mut items = Vec::new();
                for p in parts {
                    let pt = trim(p);
                    if let Some(url) = crate::bg_parse::url_value(pt) {
                        items.push(format!("url(\"{url}\")"));
                    } else if let [Token::String(s)] = pt {
                        items.push(format!("url({})", serialize(&[Token::String(s.clone())])));
                    } else if let Some(col) = serialize_specified_color(pt) {
                        items.push(col);
                    } else {
                        items.push(serialize(pt).trim().to_owned());
                    }
                }
                out.push(format!("image({})", items.join(", ")));
                changed = true;
                continue;
            }
            if lname == "cross-fade" {
                if let Some(s) = crate::gradient_serialize::serialize_cross_fade(
                    args,
                    &crate::values::LengthCtx::default(),
                    crate::color::ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false },
                    None,
                    false,
                    false,
                ) {
                    out.push(s); changed = true; continue;
                }
            }
            if lname == "light-dark" {
                let parts = split_commas(args);
                if let [l, d] = parts.as_slice() {
                    let ser_one = |p: &[Token]| {
                        let pt = trim(p);
                        ser_image_list(pt).unwrap_or_else(|| serialize(pt).trim().to_owned())
                    };
                    out.push(format!("light-dark({}, {})", ser_one(l), ser_one(d)));
                    changed = true;
                    continue;
                }
            }
            if lname.ends_with("-gradient") {
                if let Some(s) = crate::gradient_serialize::serialize_gradient_specified(&lname, args) {
                    out.push(s); changed = true; continue;
                }
            }
        }
        out.push(canonicalize_math_in_tokens(lt).unwrap_or_else(|| serialize(lt)).trim().to_owned());
    }
    changed.then(|| out.join(", "))
}

pub(crate) fn ser_clip_path(toks: &[Token]) -> Option<String> {
    crate::clip_shape::ser_clip_path_specified(toks)
}

/// A `background-position-x` / `-y` specified list: each layer a keyword, an offset, or an
/// edge keyword with its offset.
pub(crate) fn ser_position_axis(toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    for layer in split_commas(toks) {
        let kw = |c: &[Token]| comp_ident(c).map(|w| w.to_ascii_lowercase());
        out.push(match split_components(layer).as_slice() {
            [a] => kw(a).or_else(|| crate::cssom_specified::ser_lp(a))?,
            [a, b] => format!("{} {}", kw(a)?, crate::cssom_specified::ser_lp(b)?),
            _ => return None,
        });
    }
    Some(out.join(", "))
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
