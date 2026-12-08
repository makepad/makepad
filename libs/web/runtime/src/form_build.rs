#![forbid(unsafe_code)]
//! Form control types, values, range parameters and select options.

use makepad_web_dom::{Dom, ElementData, Namespace, NodeId};
use crate::js_host::WebHost;
use crate::editable::byte_at16;

/// The `type` of an `input`, lowercase; `text` when it has none.
pub(crate) fn input_type(data: &ElementData) -> String {
    data.attr("type").map_or_else(|| "text".to_string(), |t| t.trim().to_ascii_lowercase())
}

pub(crate) fn button_type(data: &ElementData) -> &'static str {
    match data.attr("type").unwrap_or("").trim() {
        t if t.eq_ignore_ascii_case("button") => "button",
        t if t.eq_ignore_ascii_case("reset") => "reset",
        _ => "submit",
    }
}

fn reflected_value(data: &ElementData) -> Option<&str> {
    let default = if data.is_html("button") { "" } else if data.is_html("input") {
        match input_type(data).as_str() {
            "checkbox" | "radio" => "on",
            "button" | "hidden" | "submit" | "reset" | "image" => "",
            _ => return None,
        }
    } else { return None };
    Some(data.attr("value").unwrap_or(default))
}

pub(crate) fn assign_value(h: &mut WebHost, node: NodeId, value: String) {
    if h.page.dom.element_data(node).and_then(reflected_value).is_some() {
        crate::custom_elements_js::set_attr(h, node, "value", Some(&value));
    } else {
        if h.page.dom.element_data(node).is_some_and(is_text_control) && value != control_value(&h.page.dom, node) {
            let end = value.encode_utf16().count();
            h.attrs.text_selection.insert(node, (end, end, "none"));
            if h.input.focus == Some(node) { h.input.caret = value.chars().count(); }
        }
        let Some(form) = h.page.dom.form_state_mut(node) else { return };
        form.value = Some(value);
        h.dirty.layout = true;
    }
}

/// Restore the selection if this control has one, or place the initial caret at the end.
pub(crate) fn focus_text(h: &mut WebHost, n: NodeId) {
    let value = control_value(&h.page.dom, n);
    h.input.caret = value.chars().count();
    let (a, b) = text_selection(h, n, &value);
    select_text(h, n, &value, a, b);
}

/// The anchor and focus, in UTF-16 units at Unicode scalar boundaries.
pub(crate) fn text_selection(h: &WebHost, node: NodeId, value: &str) -> (usize, usize) {
    let Some(&(start, end, dir)) = h.attrs.text_selection.get(&node) else {
        let caret = value.chars().take(h.input.caret).map(char::len_utf16).sum();
        return (caret, caret);
    };
    let clamp = |pos| value[..byte_at16(value, pos)].encode_utf16().count();
    let (a, b) = (clamp(start), clamp(end));
    if dir == "backward" { (b, a) } else { (a, b) }
}

pub(crate) fn select_text(h: &mut WebHost, node: NodeId, value: &str, anchor: usize, focus: usize) {
    let dir = if focus < anchor { "backward" } else if focus > anchor { "forward" } else { "none" };
    h.attrs.text_selection.insert(node, (anchor.min(focus), anchor.max(focus), dir));
    h.input.caret = value[..byte_at16(value, focus)].chars().count();
}

pub(crate) fn replace_selection(h: &mut WebHost, node: NodeId, value: &mut String, text: &str) {
    let (a, b) = text_selection(h, node, value);
    let start = a.min(b);
    value.replace_range(byte_at16(value, start)..byte_at16(value, a.max(b)), text);
    let caret = start + text.encode_utf16().count();
    select_text(h, node, value, caret, caret);
}

/// True for the `input` types edited as a line of text.
pub(crate) fn is_text_input_type(kind: &str) -> bool {
    !matches!(kind, "hidden" | "submit" | "button" | "reset" | "image" | "checkbox" | "radio" | "file" | "range")
}

pub(crate) struct RangeParams { pub min: f64, pub max: f64, pub step: f64, decimal_scale: f64 }

fn finite(raw: &str) -> Option<f64> { raw.trim().parse::<f64>().ok().filter(|v| v.is_finite()) }

fn fractional_places(raw: &str) -> i32 {
    let raw = raw.trim();
    let (mantissa, exponent) = raw.split_once(['e', 'E']).map_or((raw, 0), |(m, e)| (m, e.parse().unwrap_or(0)));
    let places = mantissa.split_once('.').map_or(0, |(_, fraction)| fraction.trim_end_matches('0').len());
    (places as i32).saturating_sub(exponent).max(0)
}

pub(crate) fn range_params(el: &ElementData) -> RangeParams {
    let min = el.attr("min").and_then(finite).unwrap_or(0.0);
    let max = el.attr("max").and_then(finite).unwrap_or(100.0).max(min);
    let step = match el.attr("step") {
        Some(s) if s.eq_ignore_ascii_case("any") => 0.0,
        s => s.and_then(finite).filter(|v| *v > 0.0).unwrap_or(1.0),
    };
    let places = ["min", "step"].iter().filter_map(|key| el.attr(key)).map(fractional_places).max().unwrap_or(0);
    RangeParams { min, max, step, decimal_scale: 10_f64.powi(places) }
}

impl RangeParams {
    pub fn snap(&self, value: f64) -> f64 {
        let v = value.clamp(self.min,self.max);
        if self.step == 0.0 { return v; }
        // Decimal steps like 0.1 are exact integers at the input's decimal scale.
        // Use this grid when its integer coordinates fit in an f64 significand.
        let scale = self.decimal_scale;
        if scale.is_finite() && self.min.abs().max(self.max.abs()).max(self.step) * scale < (1u64 << 52) as f64 {
            let base = (self.min * scale).round();
            let step = (self.step * scale).round();
            if step >= 1.0 {
                let last = ((self.max * scale - base) / step).floor();
                let count = ((v * scale - base) / step).round();
                let next = (base + (last + 1.) * step) / scale;
                let limit = if next <= self.max { last + 1. } else { last };
                return ((base + count.min(limit) * step) / scale).clamp(self.min, self.max);
            }
        }
        let count = ((v - self.min) / self.step).round();
        if !count.is_finite() { return v; }
        let last = ((self.max - self.min) / self.step).floor();
        (self.min + count.min(last) * self.step).clamp(self.min,self.max)
    }
    pub fn value(&self, el: &ElementData) -> f64 {
        let raw = el.form.as_ref().and_then(|f| f.value.as_deref()).or_else(|| el.attr("value"));
        self.snap(raw.and_then(finite).unwrap_or(self.min * 0.5 + self.max * 0.5))
    }
    pub(crate) fn progress(&self, v: f64) -> f32 {
        if self.max == self.min { return 0.; }
        let span = self.max - self.min;
        if span.is_finite() { ((v - self.min) / span) as f32 }
        else { ((v*0.5-self.min*0.5)/(self.max*0.5-self.min*0.5)) as f32 }
    }
}

pub(crate) fn is_range(el: &ElementData) -> bool {
    el.is_html("input") && el.attr("type").is_some_and(|s| s.trim().eq_ignore_ascii_case("range"))
}

/// True for a control whose value is typed.
pub(crate) fn is_text_control(data: &ElementData) -> bool {
    data.is_html("textarea") || (data.is_html("input") && is_text_input_type(&input_type(data)))
}

/// The current value of a text field, or the value a control submits.
pub(crate) fn control_value(dom: &Dom, node: NodeId) -> String {
    let Some(data) = dom.element_data(node) else {
        return String::new();
    };
    if let Some(value) = reflected_value(data) { return value.to_owned(); }
    if is_range(data) { return range_params(data).value(data).to_string(); }
    if let Some(value) = data.form.as_ref().and_then(|f| f.value.as_ref()) {
        return value.clone();
    }
    if data.is_html("textarea") {
        return dom.text_content(node);
    }
    data.attr("value").unwrap_or("").to_string()
}

pub(crate) fn collapsed(text: &str) -> String {
    text.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) struct SelectOption {
    pub node: NodeId,
    pub value: String,
    pub label: String,
}

pub(crate) fn options(dom: &Dom, select: NodeId) -> Vec<SelectOption> {
    dom.descendants(select)
        .filter(|&n| dom.is_element(n, Namespace::Html, "option"))
        .map(|node| {
            let text = collapsed(&dom.text_content(node));
            let value = dom.get_attr(node, "value").map_or_else(|| text.clone(), str::to_string);
            let label = dom.get_attr(node, "label").map_or(text, str::to_string);
            SelectOption { node, value, label }
        })
        .collect()
}

/// The chosen option: the one picked, else the last marked `selected`, else the
/// first.
pub(crate) fn selected_option(dom: &Dom, select: NodeId, options: &[SelectOption]) -> Option<usize> {
    let picked = dom.element_data(select).and_then(|d| d.form.as_ref()).and_then(|f| f.value.as_ref());
    picked
        .and_then(|value| options.iter().position(|o| &o.value == value))
        .or_else(|| options.iter().rposition(|o| dom.has_attr(o.node, "selected")))
        .or_else(|| (!options.is_empty()).then_some(0))
}

/// Patches a laid-out `PaintNode`'s `FormControlKind` in place when an
/// interactive value/caret/focus/active edit cannot affect layout geometry.
pub(crate) fn patch_paint_form(
    tree: &mut makepad_web_layout::PaintableTree,
    dom: &Dom,
    node: NodeId,
    focus: Option<NodeId>,
    caret: usize,
) -> bool {
    let Some(idx) = tree.index_of(crate::tree_build::layout_id(node)) else { return false };
    let Some(data) = dom.element_data(node) else { return false };
    match &mut tree.nodes[idx].content {
        makepad_web_layout::PaintContent::Form(kind) => match kind {
            makepad_web_types::FormControlKind::TextInput { value, caret: c, focused, .. } => {
                *value = control_value(dom, node);
                *focused = focus == Some(node);
                *c = if *focused { caret.min(value.chars().count()) } else { 0 };
                true
            }
            makepad_web_types::FormControlKind::Range { value, focused, active } => {
                let params = range_params(data);
                *value = params.progress(params.value(data));
                *focused = focus == Some(node);
                *active = data.pseudo.contains(makepad_web_dom::PseudoState::ACTIVE);
                true
            }
            makepad_web_types::FormControlKind::Button { pressed, .. } => {
                *pressed = data.pseudo.contains(makepad_web_dom::PseudoState::ACTIVE);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// The body and `Content-Type` of a POST of `fields` as `enctype`.
pub(crate) fn form_body(fields: &[(String, String)], enctype: &str, random_bytes: fn(&mut [u8]) -> std::io::Result<()>) -> (Vec<u8>, String) {
    match enctype {
        "multipart/form-data" => {
            let mut entropy = [0u8; 16];
            let _ = random_bytes(&mut entropy);
            let boundary: String = std::iter::once("----MakepadFormBoundary".to_string())
                .chain(entropy.iter().map(|b| format!("{b:02x}"))).collect();
            let escape = |s: &str| s.replace('\n', "%0A").replace('\r', "%0D").replace('"', "%22");
            let mut body = String::new();
            for (k, v) in fields {
                let v = v.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
                body += &format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{v}\r\n", escape(k));
            }
            body += &format!("--{boundary}--\r\n");
            (body.into_bytes(), format!("multipart/form-data; boundary={boundary}"))
        }
        "text/plain" => {
            let body: String = fields.iter().map(|(k, v)| format!("{k}={v}\r\n")).collect();
            (body.into_bytes(), "text/plain".into())
        }
        _ => (makepad_web_net::UrlSearchParams(fields.to_vec()).to_string().into_bytes(), "application/x-www-form-urlencoded".into()),
    }
}
