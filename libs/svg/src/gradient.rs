//! SVG 2 gradient parser for `<linearGradient>` and `<radialGradient>` elements.
//! Supports `%` and length coordinates, `fr`, clamped monotonic stops, CSS `<style>` on stops,
//! and multi-hop cycle-safe `href` inheritance of all gradient attributes.

use crate::color::parse_color_with_current;
use crate::css::{collect_element_props, CssRule};
use crate::document::{GradientKind, GradientUnits, SvgGradient};
use crate::paint::GradientStop;
use crate::transform::parse_transform;
use crate::values::{parse_alpha, parse_len, parse_spread_method, SvgLen};
use crate::xml::XmlArena;
use std::collections::{HashMap, HashSet};

fn parse_grad_units(s: &str) -> Option<GradientUnits> {
    match s.trim().to_ascii_lowercase().as_str() {
        "userspaceonuse" => Some(GradientUnits::UserSpaceOnUse),
        "objectboundingbox" => Some(GradientUnits::ObjectBoundingBox),
        _ => None,
    }
}

/// Converts a parsed `SvgLen` into an `f32` compat scalar (percentage -> 0..1 for OBB).
fn grad_len_to_f32(len: SvgLen, units: GradientUnits) -> f32 {
    match len {
        SvgLen::Pct(p) => match units {
            GradientUnits::ObjectBoundingBox => p * 0.01,
            GradientUnits::UserSpaceOnUse => p,
        },
        other => other.resolve(1.0),
    }
}

/// Parses a `<linearGradient>` or `<radialGradient>` element from an `XmlArena`.
pub fn parse_gradient_node(
    arena: &XmlArena,
    idx: usize,
    rules: &[CssRule],
    current_color: (f32, f32, f32, f32),
) -> (Option<String>, SvgGradient) {
    let el = &arena.nodes[idx];
    let is_radial = el.tag == "radialgradient";
    let mut grad = if is_radial { SvgGradient::new_radial() } else { SvgGradient::new_linear() };
    let id = el.attr("id").map(str::to_owned);

    if let Some(u) = el.attr("gradientunits").and_then(parse_grad_units) {
        grad.units = u;
        grad.units_explicit = Some(u);
    }
    if let Some(s) = el.attr("spreadmethod") {
        let sp = parse_spread_method(s);
        grad.spread = sp;
        grad.spread_explicit = Some(sp);
    }
    if let Some(t) = el.attr("gradienttransform") {
        let xf = parse_transform(t);
        grad.transform = xf;
        grad.transform_explicit = Some(xf);
    }
    grad.href = el.attr("href").and_then(|s| s.trim().strip_prefix('#')).map(str::to_owned);

    if is_radial {
        grad.cx_len = el.attr("cx").and_then(parse_len);
        grad.cy_len = el.attr("cy").and_then(parse_len);
        grad.r_len = el.attr("r").and_then(parse_len);
        grad.fx_len = el.attr("fx").and_then(parse_len);
        grad.fy_len = el.attr("fy").and_then(parse_len);
        grad.fr_len = el.attr("fr").and_then(parse_len);
    } else {
        grad.x1_len = el.attr("x1").and_then(parse_len);
        grad.y1_len = el.attr("y1").and_then(parse_len);
        grad.x2_len = el.attr("x2").and_then(parse_len);
        grad.y2_len = el.attr("y2").and_then(parse_len);
    }

    let mut prev_offset = 0.0f32;
    for &cid in &el.children {
        let child = &arena.nodes[cid];
        if child.tag != "stop" {
            continue;
        }
        let (props, _) = collect_element_props(arena, cid, rules);
        let raw_offset = props
            .get("offset")
            .and_then(|s| parse_len(s))
            .map_or(0.0, |l| match l {
                SvgLen::Pct(p) => p * 0.01,
                other => other.resolve(1.0),
            });
        // Clamp to [0, 1] and enforce monotonicity per SVG 2 §14.2.4.
        let offset = raw_offset.clamp(0.0, 1.0).max(prev_offset);
        prev_offset = offset;

        let local_cc = props
            .get("color")
            .and_then(|s| parse_color_with_current(s, current_color))
            .unwrap_or(current_color);
        let (r, g, b, mut a) = props
            .get("stop-color")
            .and_then(|s| parse_color_with_current(s, local_cc))
            .unwrap_or((0.0, 0.0, 0.0, 1.0));
        if let Some(op) = props.get("stop-opacity").and_then(|s| parse_alpha(s)) {
            a *= op;
        }
        a = a.clamp(0.0, 1.0);
        grad.stops.push(GradientStop {
            offset,
            color: [r * a, g * a, b * a, a],
        });
    }

    sync_gradient_scalars(&mut grad);
    (id, grad)
}

/// Synchronizes legacy `f32` fields (`x1..fy`, `fr`) from optional `SvgLen` fields,
/// properly defaulting `fx`/`fy` to `cx`/`cy` when unset.
pub fn sync_gradient_scalars(g: &mut SvgGradient) {
    let u = g.units;
    match g.kind {
        GradientKind::Linear => {
            g.x1 = g.x1_len.map_or(0.0, |l| grad_len_to_f32(l, u));
            g.y1 = g.y1_len.map_or(0.0, |l| grad_len_to_f32(l, u));
            g.x2 = g.x2_len.map_or(1.0, |l| grad_len_to_f32(l, u));
            g.y2 = g.y2_len.map_or(0.0, |l| grad_len_to_f32(l, u));
        }
        GradientKind::Radial => {
            g.cx = g.cx_len.map_or(0.5, |l| grad_len_to_f32(l, u));
            g.cy = g.cy_len.map_or(0.5, |l| grad_len_to_f32(l, u));
            g.r = g.r_len.map_or(0.5, |l| grad_len_to_f32(l, u));
            g.fx = g.fx_len.map_or(g.cx, |l| grad_len_to_f32(l, u));
            g.fy = g.fy_len.map_or(g.cy, |l| grad_len_to_f32(l, u));
            g.fr = g.fr_len.map_or(0.0, |l| grad_len_to_f32(l, u)).max(0.0);
        }
    }
}

/// Multi-hop, cycle-safe resolution of `href` inheritance across all gradient attributes.
pub fn resolve_all_gradient_hrefs(gradients: &mut HashMap<String, SvgGradient>) {
    let snapshot = gradients.clone();
    for (self_id, g) in gradients.iter_mut() {
        let mut visited = HashSet::new();
        visited.insert(self_id.clone());
        let mut cur = g.href.clone();
        while let Some(ref target_id) = cur.clone() {
            if visited.len() > 32 || !visited.insert(target_id.clone()) {
                break;
            }
            let Some(p) = snapshot.get(target_id) else { break };
            if g.stops.is_empty() && !p.stops.is_empty() {
                g.stops = p.stops.clone();
            }
            if g.units_explicit.is_none() {
                if let Some(u) = p.units_explicit {
                    g.units = u;
                    g.units_explicit = Some(u);
                }
            }
            if g.spread_explicit.is_none() {
                if let Some(sp) = p.spread_explicit {
                    g.spread = sp;
                    g.spread_explicit = Some(sp);
                }
            }
            if g.transform_explicit.is_none() {
                if let Some(xf) = p.transform_explicit {
                    g.transform = xf;
                    g.transform_explicit = Some(xf);
                }
            }
            g.x1_len = g.x1_len.or(p.x1_len);
            g.y1_len = g.y1_len.or(p.y1_len);
            g.x2_len = g.x2_len.or(p.x2_len);
            g.y2_len = g.y2_len.or(p.y2_len);
            g.cx_len = g.cx_len.or(p.cx_len);
            g.cy_len = g.cy_len.or(p.cy_len);
            g.r_len = g.r_len.or(p.r_len);
            g.fx_len = g.fx_len.or(p.fx_len);
            g.fy_len = g.fy_len.or(p.fy_len);
            g.fr_len = g.fr_len.or(p.fr_len);
            cur = p.href.clone();
        }
        sync_gradient_scalars(g);
    }
}
