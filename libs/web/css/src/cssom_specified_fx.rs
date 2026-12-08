//! Specified-value canonical serialization for `<image>` lists and `clip-path`
//! shapes (split out from `cssom_specified.rs` to keep every module compact).

use crate::calc_serialize::canonicalize_math_in_tokens;
use crate::color_serialize::serialize_specified_color;
use crate::shorthand::trim;
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_function, split_commas};

pub(crate) fn ser_image_list(toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    let mut changed = false;
    for layer in split_commas(toks) {
        let lt = trim(layer);
        if let Some(url) = crate::bg_parse::url_value(lt) {
            out.push(format!("url(\"{url}\")"));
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
