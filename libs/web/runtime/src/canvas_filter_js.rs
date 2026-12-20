//! `CanvasFilter` and the filter objects of `beginLayer()`: dictionaries that each name an SVG
//! filter primitive, kept as the markup of that primitive, which the painter evaluates.
#![forbid(unsafe_code)]
use crate::canvas2d::{parse_filter, Filter, FilterValue};
use crate::dom_bindings::require_args;
use crate::fetch_js::option;
use crate::js_host::{host_parts, with_host, HostClass};
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_dom::NodeId;
use std::fmt::Write;
use std::rc::Rc;

#[derive(Default)]
struct Graph {
    primitives: String,
    /// How far in pixels the result reaches beyond its input.
    reach: f32,
    /// The result inks where its input is transparent.
    floods: bool,
}

/// What primitives take as a number: converted by script's rules, and finite.
fn number(cx: &mut JsContext, v: JsValue) -> JsResult<f32> {
    let n = cx.to_number(v)?;
    if !n.is_finite() { return Err(cx.vm.type_error("A filter value is not a finite number")); }
    Ok((n as f32).clamp(f32::MIN, f32::MAX))
}

fn sequence(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<JsValue>> {
    match cx.iterable_to_list(v)? {
        Some(list) => Ok(list),
        None => Err(cx.vm.type_error("Expected a sequence of filter values")),
    }
}

fn numbers(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<f32>> {
    sequence(cx, v)?.into_iter().map(|v| number(cx, v)).collect()
}

/// One number for both axes or a sequence of two.
fn pair(cx: &mut JsContext, v: JsValue) -> JsResult<[f32; 2]> {
    if let Some(list) = cx.iterable_to_list(v)? {
        if let [x, y] = list[..] { return Ok([number(cx, x)?, number(cx, y)?]); }
    }
    Ok([number(cx, v)?; 2])
}

/// A member that is there, whatever its value: `undefined` is converted like any other.
fn member(cx: &mut JsContext, object: JsValue, name: &str) -> JsResult<Option<JsValue>> {
    let v = option(cx, object, name)?;
    if !v.is_undefined() { return Ok(Some(cx.root(v))); }
    let key = cx.vm.atoms.intern(name);
    Ok(object.as_obj().filter(|&o| cx.vm.has_property(o, key)).map(|_| v))
}

fn number_or(cx: &mut JsContext, object: JsValue, name: &str, default: f32) -> JsResult<f32> {
    member(cx, object, name)?.map_or(Ok(default), |v| number(cx, v))
}

fn keyword(cx: &mut JsContext, object: JsValue, name: &str, all: &[&'static str]) -> JsResult<&'static str> {
    let Some(v) = member(cx, object, name)? else { return Ok(all[0]) };
    let text = cx.to_string(v)?;
    match all.iter().find(|&&k| k == &*text) {
        Some(&k) => Ok(k),
        None => Err(cx.vm.type_error(&format!("Unknown filter {name}"))),
    }
}

fn list(values: &[f32]) -> String { values.iter().map(f32::to_string).collect::<Vec<_>>().join(" ") }

/// Adds the primitive `object` describes; one of an unknown name changes nothing.
fn primitive(cx: &mut JsContext, object: JsValue, graph: &mut Graph) -> JsResult<()> {
    if !object.is_object() { return Err(cx.vm.type_error("Expected a filter object")); }
    let Some(name) = member(cx, object, "name")? else { return Ok(()) };
    let name = cx.to_string(name)?;
    let out = &mut graph.primitives;
    match &*name {
        "gaussianBlur" => {
            let Some(deviation) = member(cx, object, "stdDeviation")? else {
                return Err(cx.vm.type_error("gaussianBlur requires a stdDeviation"));
            };
            let [x, y] = pair(cx, deviation)?;
            let _ = write!(out, "<feGaussianBlur stdDeviation='{x} {y}' edgeMode='none'/>");
            graph.reach += 3.0 * x.max(y).max(0.0);
        }
        "dropShadow" => {
            let (dx, dy) = (number_or(cx, object, "dx", 2.0)?, number_or(cx, object, "dy", 2.0)?);
            let [x, y] = member(cx, object, "stdDeviation")?.map_or(Ok([2.0; 2]), |v| pair(cx, v))?;
            let opacity = number_or(cx, object, "floodOpacity", 1.0)?.clamp(0.0, 1.0);
            let color = match member(cx, object, "floodColor")? {
                None => makepad_web_types::Color::BLACK,
                Some(v) => {
                    let text = cx.to_string(v)?;
                    makepad_web_css::parse_color_str(&text).ok_or_else(|| cx.vm.type_error("Unknown flood colour"))?
                }
            };
            let _ = write!(out, "<feDropShadow dx='{dx}' dy='{dy}' stdDeviation='{x} {y}' flood-color='rgb({},{},{})' flood-opacity='{}'/>",
                color.r, color.g, color.b, opacity * f32::from(color.a) / 255.0);
            graph.reach += dx.abs().max(dy.abs()) + 3.0 * x.max(y).max(0.0);
        }
        "colorMatrix" => {
            let kind = keyword(cx, object, "type", &["matrix", "saturate", "hueRotate", "luminanceToAlpha"])?;
            let values = match (kind, member(cx, object, "values")?) {
                ("luminanceToAlpha", _) | (_, None) => Vec::new(),
                ("matrix", Some(v)) => numbers(cx, v)?,
                (_, Some(v)) => vec![number(cx, v)?],
            };
            if kind == "matrix" && !matches!(values.len(), 0 | 20) { return Err(cx.vm.type_error("A colour matrix has 20 values")); }
            let _ = write!(out, "<feColorMatrix type='{kind}'");
            if !values.is_empty() { let _ = write!(out, " values='{}'", list(&values)); }
            out.push_str("/>");
            graph.floods |= kind == "matrix" && values.last().is_some_and(|&offset| offset > 0.0);
        }
        "convolveMatrix" => {
            let Some(kernel) = member(cx, object, "kernelMatrix")? else {
                return Err(cx.vm.type_error("convolveMatrix requires a kernelMatrix"));
            };
            let rows: Vec<Vec<f32>> = sequence(cx, kernel)?.into_iter().map(|row| numbers(cx, row)).collect::<JsResult<_>>()?;
            let columns = rows.first().map_or(0, Vec::len);
            if rows.is_empty() || rows.iter().any(|row| row.len() != columns) || (columns == 0 && rows.len() > 1) {
                return Err(cx.vm.type_error("The rows of a kernelMatrix have one length"));
            }
            let _ = write!(out, "<feConvolveMatrix order='{columns} {}' kernelMatrix='{}'", rows.len(), list(&rows.concat()));
            for name in ["divisor", "bias", "targetX", "targetY"] {
                let Some(v) = member(cx, object, name)? else { continue };
                let n = number(cx, v)?;
                let _ = write!(out, " {name}='{n}'");
                graph.floods |= name == "bias" && n != 0.0;
            }
            let edge = keyword(cx, object, "edgeMode", &["duplicate", "wrap", "none"])?;
            let preserve = option(cx, object, "preserveAlpha")?;
            let _ = write!(out, " edgeMode='{edge}' preserveAlpha='{}'/>", cx.vm.truthy(preserve));
            graph.reach += rows.len().max(columns) as f32;
        }
        "turbulence" => {
            let frequency = member(cx, object, "baseFrequency")?.map_or(Ok([0.0; 2]), |v| pair(cx, v))?;
            let octaves = number_or(cx, object, "numOctaves", 1.0)?;
            if frequency[0] < 0.0 || frequency[1] < 0.0 || octaves < 0.0 { return Err(cx.vm.type_error("A turbulence value is negative")); }
            let seed = number_or(cx, object, "seed", 0.0)?;
            let stitch = keyword(cx, object, "stitchTiles", &["noStitch", "stitch"])?;
            let kind = keyword(cx, object, "type", &["turbulence", "fractalNoise"])?;
            let _ = write!(out, "<feTurbulence baseFrequency='{}' numOctaves='{octaves}' seed='{seed}' stitchTiles='{stitch}' type='{kind}'/>",
                list(&frequency));
            graph.floods = true;
        }
        "componentTransfer" => {
            out.push_str("<feComponentTransfer>");
            for channel in ["R", "G", "B", "A"] {
                let function = option(cx, object, &format!("func{channel}"))?;
                if function.is_undefined() || function.is_null() { continue; }
                if !function.is_object() { return Err(cx.vm.type_error("Expected a transfer function object")); }
                cx.root(function);
                let kind = keyword(cx, function, "type", &["identity", "table", "discrete", "linear", "gamma"])?;
                let _ = write!(graph.primitives, "<feFunc{channel} type='{kind}'");
                if let Some(v) = member(cx, function, "tableValues")? {
                    let values = numbers(cx, v)?;
                    let _ = write!(graph.primitives, " tableValues='{}'", list(&values));
                }
                for name in ["slope", "intercept", "amplitude", "exponent", "offset"] {
                    let Some(v) = member(cx, function, name)? else { continue };
                    let n = number(cx, v)?;
                    let _ = write!(graph.primitives, " {name}='{n}'");
                }
                graph.primitives.push_str("/>");
                // What an alpha function makes of no ink may be ink.
                graph.floods |= channel == "A" && kind != "identity";
            }
            graph.primitives.push_str("</feComponentTransfer>");
        }
        _ => {}
    }
    Ok(())
}

/// The filters of one primitive object or of a sequence of them.
fn convert(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<Filter>> {
    let mut graph = Graph::default();
    cx.with_temp_roots(|cx| {
        for object in cx.iterable_to_list(v)?.unwrap_or_else(|| vec![v]) { primitive(cx, object, &mut graph)?; }
        Ok(())
    })?;
    if graph.primitives.is_empty() { return Ok(Vec::new()); }
    Ok(vec![Filter::Graph { primitives: graph.primitives.into(), reach: graph.reach, floods: graph.floods }])
}

fn of_object(cx: &mut JsContext, v: JsValue) -> JsResult<Option<(u64, Rc<[Filter]>)>> {
    with_host(cx, |vm, h| Ok(h.try_id(vm, v, HostClass::CanvasFilter).map(|id| (id, h.canvas_filters[&id].1.clone()))))
}

pub(crate) fn construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("CanvasFilter requires new")); }
    require_args(cx, a, 1)?;
    let target = cx.vm.native_new_target;
    let filters: Rc<[Filter]> = convert(cx, a[0])?.into();
    let default = with_host(cx, |vm, h| Ok(h.proto(vm, "CanvasFilter")))?;
    let proto = cx.prototype_for_new(target, default)?;
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    let v = h.alloc_with_proto(vm, HostClass::CanvasFilter, proto, id, vec![]);
    if let Some(object) = v.as_obj() { h.canvas_filters.insert(id, (object, filters)); }
    Ok(v)
}

/// `ctx.filter = v`; text that is no filter value is ignored.
pub(crate) fn assign(cx: &mut JsContext, n: NodeId, v: JsValue) -> JsResult<()> {
    let set = match of_object(cx, v)? {
        Some((id, filters)) => Some((FilterValue::Object(id), filters)),
        None => {
            let css = cx.to_string(v)?;
            parse_filter(&css, font_size(cx, n)?).map(|filters| (FilterValue::Css((&*css).into()), filters.into()))
        }
    };
    let (_, h) = host_parts(cx)?;
    if let (Some(set), Some(s)) = (set, h.canvases.get_mut(&n)) { (s.state.filter, s.state.filters) = set; }
    Ok(())
}

/// `filter` of the `beginLayer()` options: a `CanvasFilter`, what one is made from, or text.
pub(crate) fn of_layer(cx: &mut JsContext, n: NodeId, v: JsValue) -> JsResult<Vec<Filter>> {
    if v.is_undefined() || v.is_null() { return Ok(Vec::new()); }
    if let Some((_, filters)) = of_object(cx, v)? { return Ok(filters.to_vec()); }
    if v.is_object() { return convert(cx, v); }
    let css = cx.to_string(v)?;
    Ok(parse_filter(&css, font_size(cx, n)?).unwrap_or_default())
}

/// The size of the font of the context of `n`.
fn font_size(cx: &mut JsContext, n: NodeId) -> JsResult<f32> {
    with_host(cx, |_, h| Ok(h.canvases.get(&n).map(|s| s.state.font.size_px).unwrap_or_default()))
}
