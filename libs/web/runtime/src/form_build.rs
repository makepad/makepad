#![forbid(unsafe_code)]
//! Form control types, values, range parameters and select options.

use makepad_web_dom::{Dom, ElementData, Namespace, NodeId};
use crate::js_host::{arg, method, own, node_receiver, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::dom_adapter::is_disabled;
use crate::session::{Events, PageSession};
use makepad_js::{Atom, JsContext, JsValue, PropFlags, error::JsResult, vm::Vm};
use makepad_web_dom::NodeHandle;
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use crate::editable::byte_at16;

const INPUT_TYPES: &[&str] = &[
    "hidden", "text", "search", "tel", "url", "email", "password", "date", "month", "week", "time",
    "datetime-local", "number", "range", "color", "checkbox", "radio", "file", "submit", "image",
    "reset", "button",
];

/// The state of an `input`'s `type`, lowercase; `text` when missing or unknown.
pub(crate) fn input_type_name(data: &ElementData) -> &'static str {
    let raw = data.attr("type").map_or("", str::trim);
    INPUT_TYPES.iter().find(|t| raw.eq_ignore_ascii_case(t)).unwrap_or(&"text")
}

pub(crate) fn input_type(data: &ElementData) -> String {
    input_type_name(data).to_string()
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
        match input_type_name(data) {
            "checkbox" | "radio" => "on",
            "button" | "hidden" | "submit" | "reset" | "image" => "",
            _ => return None,
        }
    } else { return None };
    Some(data.attr("value").unwrap_or(default))
}

pub(crate) fn assign_value(h: &mut WebHost, node: NodeId, value: String) {
    let value = sanitized(h, node, value);
    crate::value_range::assigned(h, node, &value);
    store_value(h, node, value);
}

fn sanitized(h: &WebHost, node: NodeId, value: String) -> String {
    match h.page.dom.element_data(node) {
        Some(data) if data.is_html("input") => sanitize(data, input_type_name(data), value),
        // A `textarea`'s API value has only LF line breaks.
        Some(data) if data.is_html("textarea") && value.contains('\r') => {
            value.replace("\r\n", "\n").replace('\r', "\n")
        }
        _ => value,
    }
}

/// Puts `text` in place of the UTF-16 units `start..end` of the value.
pub(crate) fn replace_text(h: &mut WebHost, node: NodeId, start: usize, end: usize, text: &str) {
    let mut value = control_value(&h.page.dom, node);
    let (from, to) = (byte_at16(&value, start), byte_at16(&value, end));
    value.replace_range(from..to.max(from), text);
    let value = sanitized(h, node, value);
    crate::value_range::replaced(h, node, start, end - start, text.encode_utf16().count());
    store_value(h, node, value);
}

fn store_value(h: &mut WebHost, node: NodeId, value: String) {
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
        show_control(h, node);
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
    crate::editable::record_control(h, node, value, a, b, text);
    let start = a.min(b);
    value.replace_range(byte_at16(value, start)..byte_at16(value, a.max(b)), text);
    let added = text.encode_utf16().count();
    crate::value_range::replaced(h, node, start, a.abs_diff(b), added);
    let caret = start + added;
    select_text(h, node, value, caret, caret);
}

/// True for the `input` types edited as a line of text.
pub(crate) fn is_text_input_type(kind: &str) -> bool {
    !matches!(kind, "hidden" | "submit" | "button" | "reset" | "image" | "checkbox" | "radio" | "file" | "range")
}

/// HTML's value sanitization algorithm of an `input` in state `kind`. What the user types is
/// stored as typed; script and markup values pass through this.
pub(crate) fn sanitize(data: &ElementData, kind: &str, value: String) -> String {
    let strip_breaks = |v: String| if v.contains(['\r', '\n']) { v.replace(['\r', '\n'], "") } else { v };
    let trim = |mut v: String| {
        v.truncate(v.trim_end_matches(|c: char| c.is_ascii_whitespace()).len());
        let lead = v.len() - v.trim_start_matches(|c: char| c.is_ascii_whitespace()).len();
        v.drain(..lead);
        v
    };
    let keep = |ok: bool, v: String| if ok { v } else { String::new() };
    match kind {
        "text" | "search" | "tel" | "password" => strip_breaks(value),
        "url" => trim(strip_breaks(value)),
        "email" if data.attr("multiple").is_some() => {
            let value = strip_breaks(value);
            let mut out = String::with_capacity(value.len());
            for (i, part) in value.split(',').enumerate() {
                if i > 0 { out.push(','); }
                out.push_str(part.trim_matches(|c: char| c.is_ascii_whitespace()));
            }
            out
        }
        "email" => trim(strip_breaks(value)),
        "number" => keep(parse_float(&value).is_some(), value),
        "range" => {
            let params = range_params(data);
            params.snap(parse_float(&value).unwrap_or(params.min * 0.5 + params.max * 0.5)).to_string()
        }
        "color" => match value.strip_prefix('#') {
            Some(hex) if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) => value.to_ascii_lowercase(),
            _ => "#000000".into(),
        },
        "date" | "month" | "week" | "time" => keep(value_to_number(kind, &value).is_some(), value),
        "datetime-local" => value_to_number(kind, &value)
            .and_then(|n| number_to_value(kind, n)).unwrap_or_default(),
        _ => value,
    }
}

/// A "valid floating-point number", finite.
pub(crate) fn parse_float(s: &str) -> Option<f64> {
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let body = s.strip_prefix('-').unwrap_or(s);
    let (mantissa, exponent) = body.split_once(['e', 'E']).map_or((body, None), |(m, e)| (m, Some(e)));
    if exponent.is_some_and(|e| !digits(e.strip_prefix(['+', '-']).unwrap_or(e))) { return None; }
    let ok = match mantissa.split_once('.') {
        Some((int, fraction)) => (int.is_empty() || digits(int)) && digits(fraction),
        None => digits(mantissa),
    };
    ok.then(|| s.parse::<f64>().ok()).flatten().filter(|v| v.is_finite())
}

const DAY_MS: f64 = 86_400_000.;

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn number_field(s: &str, len: std::ops::RangeInclusive<usize>) -> Option<i64> {
    (len.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
}

/// The first Monday of ISO week-year `y`, in days.
fn week_one(y: i64) -> i64 {
    let jan4 = days_from_civil(y, 1, 4);
    jan4 - (jan4 + 3).rem_euclid(7)
}

fn parse_year(s: &str) -> Option<i64> { number_field(s, 4..=6).filter(|&y| y > 0) }

fn parse_date(s: &str) -> Option<i64> {
    let mut parts = s.split('-');
    let y = parse_year(parts.next()?)?;
    let m = number_field(parts.next()?, 2..=2)?;
    let d = number_field(parts.next()?, 2..=2)?;
    if parts.next().is_some() || !(1..=12).contains(&m) || d < 1 { return None; }
    let days = days_from_civil(y, m, d);
    (civil_from_days(days) == (y, m, d)).then_some(days)
}

/// Milliseconds since midnight of `HH:MM[:SS[.sss]]`.
fn parse_time(s: &str) -> Option<i64> {
    let mut parts = s.split(':');
    let h = number_field(parts.next()?, 2..=2).filter(|&v| v < 24)?;
    let m = number_field(parts.next()?, 2..=2).filter(|&v| v < 60)?;
    let mut ms = 0;
    if let Some(seconds) = parts.next() {
        let (whole, fraction) = seconds.split_once('.').map_or((seconds, None), |(a, b)| (a, Some(b)));
        ms = number_field(whole, 2..=2).filter(|&v| v < 60)? * 1000;
        if let Some(f) = fraction { ms += number_field(f, 1..=3)? * 10_i64.pow(3 - f.len() as u32); }
    }
    parts.next().is_none().then_some(h * 3_600_000 + m * 60_000 + ms)
}

/// The number `valueAsNumber` reads from `s` for an `input` in state `kind`.
pub(crate) fn value_to_number(kind: &str, s: &str) -> Option<f64> {
    match kind {
        "number" | "range" => parse_float(s),
        "date" => parse_date(s).map(|d| d as f64 * DAY_MS),
        "month" => {
            let (y, m) = s.split_once('-')?;
            let m = number_field(m, 2..=2).filter(|m| (1..=12).contains(m))?;
            Some(((parse_year(y)? - 1970) * 12 + m - 1) as f64)
        }
        "week" => {
            let (y, w) = s.split_once("-W")?;
            let (y, w) = (parse_year(y)?, number_field(w, 2..=2)?);
            let weeks = (week_one(y + 1) - week_one(y)) / 7;
            (1..=weeks).contains(&w).then(|| (week_one(y) + (w - 1) * 7) as f64 * DAY_MS)
        }
        "time" => parse_time(s).map(|ms| ms as f64),
        "datetime-local" => {
            let (date, time) = s.split_once(['T', ' '])?;
            Some(parse_date(date)? as f64 * DAY_MS + parse_time(time)? as f64)
        }
        _ => None,
    }
}

fn time_string(ms: i64) -> String {
    let (h, m, s, f) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
    match (s, f) {
        (0, 0) => format!("{h:02}:{m:02}"),
        (_, 0) => format!("{h:02}:{m:02}:{s:02}"),
        _ => format!("{h:02}:{m:02}:{s:02}.{f:03}"),
    }
}

fn date_string(days: i64) -> Option<String> {
    let (y, m, d) = civil_from_days(days);
    (y > 0).then(|| format!("{y:04}-{m:02}-{d:02}"))
}

/// The inverse of [`value_to_number`]; `None` when the state has no string for `n`.
pub(crate) fn number_to_value(kind: &str, n: f64) -> Option<String> {
    // Past these a date is outside what `Date` holds.
    if !n.is_finite() || (!matches!(kind, "number" | "range") && n.abs() > 8.64e15) { return None; }
    let days = (n / DAY_MS).floor() as i64;
    let of_day = n.rem_euclid(DAY_MS).floor() as i64;
    match kind {
        "number" | "range" => Some(makepad_js::value::number_to_string(n)),
        "date" => date_string(days),
        "month" => {
            let months = n.floor() as i64;
            let y = 1970 + months.div_euclid(12);
            (y > 0).then(|| format!("{y:04}-{:02}", months.rem_euclid(12) + 1))
        }
        "week" => {
            let y = civil_from_days(days + 3 - (days + 3).rem_euclid(7)).0;
            (y > 0).then(|| format!("{y:04}-W{:02}", (days - week_one(y)) / 7 + 1))
        }
        "time" => Some(time_string(of_day)),
        "datetime-local" => Some(format!("{}T{}", date_string(days)?, time_string(of_day))),
        _ => None,
    }
}

/// `min`, `max`, the allowed step and the step base of an `input`, in `valueAsNumber` units.
pub(crate) struct StepRange { pub min: Option<f64>, pub max: Option<f64>, pub step: Option<f64>, base: f64, places: i32 }

impl StepRange {
    /// `None` for a state `min`, `max` and `step` do not apply to.
    pub fn of(data: &ElementData, kind: &str) -> Option<Self> {
        let (scale, default_step, base) = match kind {
            "number" | "range" => (1., 1., 0.),
            "date" => (DAY_MS, 1., 0.),
            "month" => (1., 1., 0.),
            "week" => (7. * DAY_MS, 1., -259_200_000.),
            "time" | "datetime-local" => (1000., 60., 0.),
            _ => return None,
        };
        let number = |name: &str| data.attr(name).and_then(|v| value_to_number(kind, v));
        let range = kind == "range";
        let (min, max) = (number("min").or(range.then_some(0.)), number("max").or(range.then_some(100.)));
        let step = match data.attr("step") {
            Some(s) if s.eq_ignore_ascii_case("any") => None,
            s => Some(s.and_then(parse_float).filter(|v| *v > 0.).unwrap_or(default_step) * scale),
        };
        let places = ["min", "step"].iter().filter_map(|key| data.attr(key)).map(fractional_places).max().unwrap_or(0);
        Some(Self { min, max, step, base: number("min").or_else(|| number("value")).unwrap_or(base), places })
    }

    /// The multiple of `step` above the base that `v` is at, fractional when off the grid.
    fn steps(&self, v: f64, step: f64) -> (f64, bool) {
        let q = (v - self.base) / step;
        (q, (q - q.round()).abs() <= 1e-7 * q.abs().max(1.))
    }

    pub fn mismatch(&self, v: f64) -> bool {
        self.step.is_some_and(|step| !self.steps(v, step).1)
    }

    /// `stepUp(n)` (`n` negated for `stepDown`); `None` leaves the value as it is.
    pub fn step_by(&self, value: f64, n: f64, step: f64) -> Option<f64> {
        let at = |k: f64| {
            let v = self.base + k * step;
            let scale = 10_f64.powi(self.places);
            if self.places > 0 && (v * scale).is_finite() { (v * scale).round() / scale } else { v }
        };
        if self.min.zip(self.max).is_some_and(|(min, max)| {
            min > max || at(((min - self.base) / step - 1e-7).ceil()) > max
        }) {
            return None;
        }
        let (q, aligned) = self.steps(value, step);
        let mut next = if aligned { at(q.round() + n) } else { at(if n < 0. { q.floor() } else { q.ceil() }) };
        if let Some(min) = self.min.filter(|&min| next < min) { next = at(((min - self.base) / step - 1e-7).ceil()); }
        if let Some(max) = self.max.filter(|&max| next > max) { next = at(((max - self.base) / step + 1e-7).floor()); }
        (!(n < 0. && next > value || n > 0. && next < value)).then_some(next)
    }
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
    data.is_html("textarea") || (data.is_html("input") && is_text_input_type(input_type_name(data)))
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
    let value = data.attr("value").unwrap_or("").to_owned();
    if data.is_html("input") { sanitize(data, input_type_name(data), value) } else { value }
}

pub(crate) fn collapsed(text: &str) -> String {
    let mut words = text.split_ascii_whitespace();
    let Some(first) = words.next() else { return String::new() };
    let mut out = first.to_owned();
    for word in words {
        out.push(' ');
        out.push_str(word);
    }
    out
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
            let (value, label) = (dom.get_attr(node, "value"), dom.get_attr(node, "label"));
            let text = || collapsed(&dom.text_content(node));
            let (value, label) = match (value, label) {
                (Some(value), Some(label)) => (value.to_owned(), label.to_owned()),
                (Some(value), None) => (value.to_owned(), text()),
                (None, Some(label)) => (text(), label.to_owned()),
                (None, None) => { let text = text(); (text.clone(), text) }
            };
            SelectOption { node, value, label }
        })
        .collect()
}

/// Resolve the recorded value (including the explicit empty selection) before
/// applying the same default selection rules as the HTML option collection.
pub(crate) fn selected_option(dom: &Dom, select: NodeId, options: &[SelectOption]) -> Option<usize> {
    let data = dom.element_data(select)?;
    if let Some(value) = data.form.as_ref().and_then(|f| f.value.as_deref()) {
        if value == "\0" { return None; }
        if let Some(index) = options.iter().position(|o| o.value == value) { return Some(index); }
        // An option without a value attribute changes value when its text
        // changes. Only the explicit sentinel means the selection was cleared.
    }
    let selected = |o: &SelectOption| dom.has_attr(o.node, "selected");
    if data.attr("multiple").is_some() { return options.iter().position(selected); }
    options.iter().rposition(selected).or_else(|| {
        if crate::tree_build::list_box::is_list_box(data) { return None; }
        options.iter().position(|o| !is_disabled(dom, o.node))
    })
}

/// Shows the value, checkedness, caret, focus and press of the control `node` in its laid-out box.
/// `false` when a layout must: one is due anyway, or the control lays out what changed.
pub(crate) fn patch_control(h: &mut WebHost, node: NodeId) -> bool {
    if h.dirty.style || h.dirty.layout || !patch_paint_form(&mut h.paint_tree, &h.page.dom, node, h.input.focus, h.input.caret) {
        return false;
    }
    if let Some(scene) = h.paint_cache.scene.as_mut() { scene.changed(crate::tree_build::layout_id(node)); }
    h.paint_cache.drop_window();
    h.dirty.paint = true;
    true
}

/// Shows that the control `node` is pressed, or no longer, in its box.
pub(crate) fn show_press(h: &mut WebHost, node: NodeId) {
    h.in_view_of(node, |h| patch_control(h, node));
}

/// Shows a new value, caret or focus of `node` in the document it is in: in its laid-out box, or
/// by laying out again what that cannot show.
pub(crate) fn show_control(h: &mut WebHost, node: NodeId) {
    h.in_view_of(node, |h| {
        crate::editable::invalidate_focus_text_overflow(h, node);
        if h.dirty.style || patch_control(h, node) || h.paint_tree.index_of(crate::tree_build::layout_id(node)).is_none() { return; }
        let Some(e) = h.page.dom.element_data(node) else { return };
        if e.is_html("textarea") {
            crate::session::push_unique(&mut h.dirty.local_layout_roots, [node]);
        } else if is_text_control(e) || crate::tree_build::is_range(e) {
            h.dirty.layout = true;
        }
    });
}

/// Patches a laid-out `PaintNode`'s `FormControlKind` in place when an
/// interactive value/caret/focus/active edit cannot affect layout geometry.
fn patch_paint_form(
    tree: &mut makepad_web_layout::PaintableTree,
    dom: &Dom,
    node: NodeId,
    focus: Option<NodeId>,
    caret: usize,
) -> bool {
    let Some(idx) = tree.index_of(crate::tree_build::layout_id(node)) else { return false };
    let Some(data) = dom.element_data(node) else { return false };
    match &mut tree.nodes[idx].content {
        makepad_web_layout::PaintContent::Form(kind) => match Arc::make_mut(kind) {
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
            makepad_web_types::FormControlKind::Checkbox { checked } | makepad_web_types::FormControlKind::Radio { checked } => {
                *checked = crate::dom_adapter::is_checked(data);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// Only order and focus history live here. The media subsystem owns open state.
struct Layer {
    node: NodeHandle,
    previous: Option<NodeHandle>,
    modal: bool,
}

impl Layer {
    fn active(&self, h: &WebHost) -> Option<NodeId> {
        let n = h.page.dom.resolve(self.node)?;
        let open = if self.modal {
            h.media.modal_dialogs.contains(&n) && h.page.dom.has_attr(n, "open")
        } else {
            h.media.open_popovers.contains(&n) && h.page.dom.has_attr(n, "popover")
        };
        (open && h.is_in_active_doc(n)).then_some(n)
    }
}

#[derive(Default)]
pub(crate) struct FormInteraction {
    originals: std::collections::HashMap<&'static str, Atom>,
    layers: Vec<Layer>,
    invalid: Option<NodeHandle>,
    pending: Option<PendingPicker>,
}

fn modal_for(h: &WebHost, doc: NodeId) -> Option<NodeId> {
    h.sub.edit.st.forms.layers.iter().rev().filter(|l| l.modal)
        .filter_map(|l| l.active(h)).find(|&n| h.owner_document(n) == doc)
}

fn original(cx: &mut JsContext, interface: &str, name: &'static str) -> JsResult<JsValue> {
    use makepad_js::object::SlotValue;
    let (vm, h) = host_parts(cx)?;
    let key = h.sub.edit.st.forms.originals[name];
    let proto = h.proto(vm, interface);
    if let Some((SlotValue::Data(f), _)) = vm.get_own(proto, key) { return Ok(f); }
    // A frame clones the public bindings only. Materialize the private
    // native method in the caller's realm, retaining its own intrinsics.
    let root = h.proto_for_realm(makepad_js::RealmId(0), interface);
    let Some((SlotValue::Data(f), _)) = vm.get_own(root, key) else {
        return Err(vm.type_error("Missing native control binding"));
    };
    let Some(local) = f.as_obj().and_then(|f| vm.clone_native_fn_in_current_realm(f)) else {
        return Err(vm.type_error("Expected a native control method"));
    };
    let value = JsValue::from_obj(local);
    vm.define_value(proto, key, value, PropFlags::NONE);
    Ok(value)
}

/// Keep the realm's implementation of each state transition, including its
/// cancelable events. Only a successful change of membership changes order.
pub(crate) fn layer_action(cx: &mut JsContext, target: JsValue, args: &[JsValue], name: &'static str) -> JsResult<JsValue> {
    let modal = matches!(name, "showModal" | "close");
    let interface = if modal { "HTMLDialogElement" } else { "HTMLElement" };
    let (handle, was, previous) = with_dom_node(cx, target, |_, h, node| {
        let dom = &h.page.dom;
        Ok((dom.handle(node), h.media.in_top_layer(node), h.input.focus.and_then(|n| dom.handle(n))))
    })?;
    let method = original(cx, interface, name)?;
    let result = cx.call(method, target, args)?;
    let Some(handle) = handle else { return Ok(result) };
    let restore = with_host(cx, |_, h| {
        let Some(node) = h.page.dom.resolve(handle) else { return Ok(None) };
        let open = if modal { h.media.modal_dialogs.contains(&node) } else { h.media.open_popovers.contains(&node) };
        if open == was { return Ok(None); }
        let mut layers = std::mem::take(&mut h.sub.edit.st.forms.layers);
        let old = layers.iter().rposition(|l| l.node == handle).map(|i| layers.remove(i));
        layers.retain(|l| l.active(h).is_some());
        if open { layers.push(Layer { node: handle, previous, modal }); }
        h.sub.edit.st.forms.layers = layers;
        if open && modal && !h.input.focus.is_some_and(|f| h.page.dom.is_shadow_including_ancestor(node, f)) {
            let first = modal_stops(h, node).first().copied().unwrap_or(node);
            crate::interaction::clear_focus(h);
            crate::interaction::give_focus(h, first);
        }
        let restore = old.and_then(|l| l.previous).and_then(|p| h.page.dom.resolve(p));
        Ok(restore.filter(|_| h.input.focus.is_none_or(|f| h.page.dom.is_shadow_including_ancestor(node, f))))
    })?;
    if let Some(n) = restore {
        let element = with_host(cx, |vm, h| Ok(h.wrap_node(vm, n)))?;
        crate::focus_js::focus_element(cx, element, &[], true)?;
    }
    Ok(result)
}

fn modal_stops(h: &WebHost, root: NodeId) -> Vec<NodeId> {
    let dom = &h.page.dom;
    let mut stack = vec![root];
    let mut stops = Vec::new();
    while let Some(node) = stack.pop() {
        if dom.has_attr(node, "hidden") || dom.has_attr(node, "inert") { continue; }
        if node != root {
            if let Some(index) = crate::frame_input::sequential_tab_index(dom, node) {
                if h.has_box(node) && !crate::focus_js::is_inert(h, node) { stops.push((index, node)); }
            }
        }
        stack.extend(dom.flat_children(node).into_iter().rev());
    }
    stops.sort_by_key(|&(index, _)| (index == 0, index));
    stops.into_iter().map(|(_, node)| node).collect()
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    for interface in ["HTMLFormElement", "HTMLInputElement", "HTMLTextAreaElement", "HTMLSelectElement",
        "HTMLButtonElement", "HTMLFieldSetElement", "HTMLOutputElement", "HTMLObjectElement"] {
        let proto = h.proto(vm, interface);
        method(vm, proto, "reportValidity", 0, |cx, t, _| {
            let root = node_receiver(cx, t)?;
            report_validity(cx, root).map(JsValue::from_bool)
        });
    }
    // Private slots keep the pristine methods alive in their own realm.
    for (interface, name) in [("HTMLDialogElement", "showModal"), ("HTMLDialogElement", "close"),
        ("HTMLElement", "showPopover"), ("HTMLElement", "hidePopover"), ("HTMLElement", "togglePopover"),
        ("EventTarget", "addEventListener")] {
        let proto = h.proto(vm, interface);
        let key = vm.atoms.new_private(name.into());
        let value = own(vm, proto, name);
        vm.define_value(proto, key, value, PropFlags::NONE);
        h.sub.edit.st.forms.originals.insert(name, key);
    }
    macro_rules! watch {
        ($iface:literal, $name:literal) => {
            method(vm, h.proto(vm, $iface), $name, 0, |cx, t, a| layer_action(cx, t, a, $name))
        };
    }
    watch!("HTMLDialogElement", "showModal");
    watch!("HTMLDialogElement", "close");
    watch!("HTMLElement", "showPopover");
    watch!("HTMLElement", "hidePopover");
    watch!("HTMLElement", "togglePopover");
    method(vm, h.proto(vm, "Element"), "focus", 0, |cx, t, a| {
        let allowed = with_dom_node(cx, t, |_, h, n| {
            Ok(modal_for(h, h.owner_document(n)).is_none_or(|modal| h.page.dom.is_shadow_including_ancestor(modal, n)))
        })?;
        if !allowed { return Ok(JsValue::UNDEFINED); }
        crate::focus_js::focus_element(cx, t, a, true)
    });
    let click = vm.new_native_fn("picker activation", 1, picker_click, false);
    let key = vm.atoms.new_private("picker activation".into());
    h.sub.edit.st.forms.originals.insert("picker activation", key);
    vm.define_value(h.proto(vm, "HTMLElement"), key, JsValue::from_obj(click), PropFlags::NONE);
    for interface in ["HTMLInputElement", "HTMLSelectElement"] {
        method(vm, h.proto(vm, interface), "showPicker", 0, |cx, t, _| with_dom_node(cx, t, |vm, h, node| {
            if is_disabled(&h.page.dom, node) || h.page.dom.has_attr(node, "readonly") {
                return Err(h.dom_exception(vm, "InvalidStateError", "Control is not mutable"));
            }
            if !h.has_user_activation() {
                return Err(h.dom_exception(vm, "NotAllowedError", "Opening a picker requires a user gesture"));
            }
            open_picker(h, node);
            Ok(JsValue::UNDEFINED)
        }));
    }
}

pub(crate) fn report_validity(cx: &mut JsContext, root: NodeId) -> JsResult<bool> {
    use crate::collections_js::{eval_collection, LiveCollection, LiveCollectionKind};
    use crate::html_controls::{will_validate, validity_bits};
    let invalid = with_host(cx, |_, h| {
        h.sub.edit.st.forms.invalid = None;
        let controls = if h.page.dom.is_element(root, Namespace::Html, "form") {
            eval_collection(h, &LiveCollection { root, kind: LiveCollectionKind::Elements }).to_vec()
        } else { vec![root] };
        Ok(controls.into_iter().filter(|&n| will_validate(&h.page.dom, n) && validity_bits(h, n) != 0)
            .filter_map(|n| h.page.dom.handle(n)).collect::<Vec<_>>())
    })?;
    let mut first = None;
    for &handle in &invalid {
        let Some(node) = with_host(cx, |_, h| Ok(h.page.dom.resolve(handle)))? else { continue };
        if crate::platform_js::fire_at(cx, node, "Event", "invalid", false, true)? && first.is_none() {
            first = Some(handle);
        }
    }
    if let Some(handle) = first {
        let target = with_host(cx, |vm, h| {
            let Some(node) = h.page.dom.resolve(handle).filter(|&n| h.is_in_active_doc(n)
                && will_validate(&h.page.dom, n) && validity_bits(h, n) != 0) else { return Ok(None) };
            h.sub.edit.st.forms.invalid = Some(handle);
            Ok(Some(h.wrap_node(vm, node)))
        })?;
        if let Some(target) = target { crate::focus_js::focus_element(cx, target, &[], true)?; }
    }
    Ok(invalid.is_empty())
}

impl PageSession {
    pub fn reported_validation(&self) -> Option<(u32, String)> {
        let h = &self.host;
        let n = h.page.dom.resolve(h.sub.edit.st.forms.invalid?)?;
        if !h.is_in_active_doc(n) || !crate::html_controls::will_validate(&h.page.dom, n) { return None; }
        let flag = crate::html_controls::validity_bits(h, n).trailing_zeros() as usize;
        let text = crate::html_controls::VALIDITY_FLAGS.get(flag)?.1;
        Some((n.0.get(), h.attrs.custom_validity.get(&n).cloned().unwrap_or_else(|| text.to_string())))
    }

    pub fn top_layer_order(&self) -> Vec<u32> {
        self.host.sub.edit.st.forms.layers.iter().filter_map(|l| l.active(&self.host)).map(|n| n.0.get()).collect()
    }

    pub(crate) fn top_layer_key(&mut self, key: &str, shift: bool, events: &mut Events) -> bool {
        let h = &mut self.host;
        if key == "Escape" {
            if let Some(invalid) = h.sub.edit.st.forms.invalid.take() {
                if h.page.dom.resolve(invalid).is_some_and(|n| Some(n) == h.input.focus && crate::html_controls::validity_bits(h, n) != 0) {
                    return true;
                }
            }
        }
        let focus = h.input.focus;
        let doc = focus.map_or(h.page.doc, |n| h.owner_document(n));
        if key == "Escape" {
            let Some((n, modal)) = h.sub.edit.st.forms.layers.iter().rev().find_map(|l| {
                l.active(h).filter(|&n| h.owner_document(n) == doc
                    && (l.modal || !h.page.dom.get_attr(n, "popover").is_some_and(|s| s.eq_ignore_ascii_case("manual"))))
                    .map(|n| (n, l.modal))
            }) else { return false };
            self.run_edit(events, |cx| {
                if modal && !crate::platform_js::fire_at(cx, n, "Event", "cancel", false, true)? { return Ok(()); }
                let target = with_host(cx, |vm, h| Ok(h.wrap_node(vm, n)))?;
                layer_action(cx, target, &[], if modal { "close" } else { "hidePopover" }).map(|_| ())
            });
            return true;
        }
        if key == "Tab" {
            let Some(root) = modal_for(h, doc) else { return false };
            let stops = modal_stops(h, root);
            let current = stops.iter().position(|&n| Some(n) == focus);
            let next = match (current, shift) {
                (Some(i), true) if i > 0 => stops.get(i - 1),
                (Some(i), false) => stops.get(i + 1).or(stops.first()),
                (_, true) => stops.last(),
                _ => stops.first(),
            }.copied().unwrap_or(root);
            self.set_focus(Some(next), events);
            return true;
        }
        let Some(n) = focus else { return false };
        if matches!(key, "ArrowUp" | "ArrowDown" | "Home" | "End")
            && h.page.dom.element_data(n).is_some_and(|el| el.is_html("select") && !crate::tree_build::list_box::is_list_box(el)) {
            if is_disabled(&h.page.dom, n) { return true; }
            // Navigate by option identity. Values are not unique and disabled
            // options can occur at either end of the list.
            let current = crate::html_controls::selected_options(h, n).first().copied();
            let all = crate::html_controls::options_of(h, n);
            let pos = current.and_then(|opt| all.iter().position(|&id| id == opt));
            let enabled = |&&id: &&NodeId| !is_disabled(&h.page.dom, id);
            let next = match key {
                "ArrowUp" => all[..pos.unwrap_or(all.len())].iter().rev().find(enabled),
                "ArrowDown" => all[pos.map_or(0, |i| i + 1)..].iter().find(enabled),
                "Home" => all.iter().find(enabled),
                _ => all.iter().rev().find(enabled),
            };
            if let Some(&next) = next.filter(|&&opt| current != Some(opt)) {
                crate::html_controls::set_option_selected(h, next, true);
                self.control_changed(n, events);
            }
            return true;
        }
        matches!(key, " " | "Enter" | "F4") && (key == "F4" || picker_kind(h, n) != Some("number"))
            && open_picker(h, n)
    }

    pub(crate) fn picker_owns_input(&self) -> bool {
        let h = &self.host;
        h.sub.edit.st.forms.pending.as_ref().is_some_and(|p| h.page.dom.resolve(p.node).is_some_and(|n| Some(n) == h.input.focus))
    }
}

// Each placement queues its own prompts. Only the live document owns the
// request, so closing the page also releases an unclaimed prompt.
use crate::embedded_navigation::FrameResponses;

type PickedFiles = Vec<(String, String, Arc<[u8]>)>;
type PickerAnswer = (Option<usize>, Option<String>, PickedFiles);

pub struct FormPicker {
    pub kind: String,
    pub value: String,
    pub multiple: bool,
    pub accept: String,
    pub options: Vec<makepad_web_types::WebA11yOptionSummary>,
    pub anchor: makepad_web_types::Rect,
    pub step: Box<dyn Fn(&str, i32) -> Option<String> + Send>,
    pub reply: Box<dyn FnOnce(Option<usize>, Option<String>, PickedFiles) + Send>,
}

pub(crate) struct PickerRequest {
    owner: Weak<FrameResponses>,
    prompt: Mutex<Option<FormPicker>>,
}

struct PendingPicker {
    request: Arc<PickerRequest>,
    node: NodeHandle,
    document: NodeHandle,
    kind: &'static str,
    options: Vec<NodeHandle>,
    answer: mpsc::Receiver<PickerAnswer>,
}

static WAKE_PICKERS: OnceLock<fn()> = OnceLock::new();

impl FrameResponses {
    pub fn set_form_picker_waker(wake: fn()) { let _ = WAKE_PICKERS.set(wake); }

    /// The UI never waits for a site. Retry on the next signal after contention.
    pub fn take_form_picker(self: &Arc<Self>) -> Option<FormPicker> {
        let Ok(mut queue) = self.pickers.try_lock() else {
            if let Some(wake) = WAKE_PICKERS.get() { wake(); }
            return None;
        };
        let request = loop {
            if let Some(request) = queue.pop_front()?.upgrade() { break request; }
        };
        drop(queue);
        let prompt = request.prompt.try_lock().ok()?.take();
        prompt
    }
}

fn picker_kind(h: &WebHost, node: NodeId) -> Option<&'static str> {
    let el = h.page.dom.element_data(node)?;
    if el.is_html("select") && !crate::tree_build::list_box::is_list_box(el) { return Some("select"); }
    if !el.is_html("input") || el.attr("readonly").is_some() { return None; }
    let kind = input_type_name(el);
    matches!(kind, "date" | "time" | "color" | "number" | "file").then_some(kind)
}

fn picker_click(cx: &mut JsContext, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h, node) = node_parts(cx, t)?;
    let id = h.receiver_id(vm, arg(args, 0), HostClass::Event)?;
    let event = &h.live_events[&id];
    if event.trusted && event.dispatching && event.target == t && !event.event.default_prevented()
        && h.input.user_activation && open_picker(h, node) {
        // The picker commits the selection. Don't also advance to the next option.
        if let Some(live) = h.live_events.get_mut(&id) { live.event.prevent_default(); }
    }
    Ok(JsValue::UNDEFINED)
}

fn open_picker(h: &mut WebHost, node: NodeId) -> bool {
    let Some(owner) = h.config.frame_responses.clone() else { return false };
    let Some(kind) = picker_kind(h, node) else { return false };
    if !h.is_in_active_doc(node) || is_disabled(&h.page.dom, node) || !h.has_user_activation() { return false; }
    let doc = h.owner_document(node);
    if !h.page.dom.is_connected(doc, node) || modal_for(h, doc).is_some_and(|m| !h.page.dom.is_shadow_including_ancestor(m, node)) {
        return false;
    }
    let Some(handle) = h.page.dom.handle(node) else { return false };
    let Some(document) = h.page.dom.handle(doc) else { return false };
    if let Some(pending) = &h.sub.edit.st.forms.pending { return pending.node == handle; }
    let mut ids = Vec::new();
    let mut rows = Vec::new();
    if kind == "select" {
        let selected = crate::html_controls::selected_options(h, node).first().copied();
        let dom = &h.page.dom;
        for opt in options(dom, node) {
            let Some(id) = dom.handle(opt.node) else { continue };
            ids.push(id);
            rows.push(makepad_web_types::WebA11yOptionSummary {
                value: opt.value.into(), label: opt.label.into(), selected: Some(opt.node) == selected, disabled: is_disabled(dom, opt.node),
            });
        }
        if rows.is_empty() { return false; }
    }
    let dom = &h.page.dom;
    let (send, answer) = mpsc::sync_channel(1);
    let wake = h.config.wake.clone();
    let range = dom.element_data(node).and_then(|el| StepRange::of(el, kind));
    let prompt = FormPicker {
        step: Box::new(move |value, delta| {
            if kind == "color" {
                let rgb = u32::from_str_radix(value.strip_prefix('#')?, 16).ok()?;
                let channel = |shift: u32| ((rgb >> shift) & 255).saturating_add_signed(delta).min(255);
                return Some(format!("#{:02x}{:02x}{:02x}", channel(16), channel(8), channel(0)));
            }
            let r = range.as_ref()?;
            let current = value_to_number(kind, value).or(r.min).unwrap_or(0.);
            let next = r.step_by(current, f64::from(delta), r.step?)?;
            number_to_value(kind, next)
        }),
        kind: kind.into(), value: control_value(dom, node), multiple: dom.has_attr(node, "multiple"),
        accept: dom.get_attr(node, "accept").unwrap_or_default().into(), options: rows,
        anchor: crate::elem_bindings::client_bounds(&h.paint_tree, dom, node),
        reply: Box::new(move |option, value, files| {
            if send.try_send((option, value, files)).is_ok() {
                if let Some(wake) = wake { wake(); }
            }
        }),
    };
    let request = Arc::new(PickerRequest { owner: Arc::downgrade(&owner), prompt: Mutex::new(Some(prompt)) });
    let mut queue = owner.pickers.lock().unwrap_or_else(|p| p.into_inner());
    queue.retain(|old| old.strong_count() > 0);
    queue.push_back(Arc::downgrade(&request));
    drop(queue);
    h.sub.edit.st.forms.pending = Some(PendingPicker { request, node: handle, document, kind, options: ids, answer });
    h.consume_user_activation();
    if let Some(wake) = WAKE_PICKERS.get() { wake(); }
    true
}

impl PageSession {
    /// Attach the same native activation handler once per control. It only acts on
    /// trusted clicks, after the control's own cancelable handlers.
    pub(crate) fn press_picker(&mut self, n: NodeId, events: &mut Events) {
        if self.host.config.frame_responses.is_none() || picker_kind(&self.host, n).is_none() { return; }
        self.run_edit(events, |cx| {
            let add = original(cx, "EventTarget", "addEventListener")?;
            let listener = original(cx, "HTMLElement", "picker activation")?;
            let click = cx.vm.new_string("click");
            let target = with_host(cx, |vm, h| Ok(h.wrap_node(vm, n)))?;
            cx.call(add, target, &[click, listener]).map(|_| ())
        });
    }

    pub(crate) fn step_pickers(&mut self, events: &mut Events) {
        let h = &mut self.host;
        let Some(pending) = &h.sub.edit.st.forms.pending else { return };
        let answer = match pending.answer.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            result => result,
        };
        let Some(pending) = h.sub.edit.st.forms.pending.take() else { return };
        let dom = &h.page.dom;
        let Some(node) = dom.resolve(pending.node) else { return };
        if !h.config.frame_responses.as_ref().is_some_and(|owner| pending.request.owner.ptr_eq(&Arc::downgrade(owner)))
            || dom.resolve(pending.document) != Some(h.owner_document(node)) || !h.is_in_active_doc(node)
            || is_disabled(dom, node) || picker_kind(h, node) != Some(pending.kind) { return; }
        let (index, value, files) = answer.unwrap_or_default();
        match pending.kind {
            "select" => {
                let Some(option) = index.and_then(|i| pending.options.get(i)).and_then(|&id| dom.resolve(id)) else { return };
                if is_disabled(dom, option) || !crate::html_controls::options_of(h, node).contains(&option)
                    || crate::html_controls::selected_options(h, node).contains(&option) { return; }
                crate::html_controls::set_option_selected(h, option, true);
            }
            "file" if files.is_empty() => {
                self.fire_node(node, "cancel", "Event", true, false, Default::default(), events);
                return;
            }
            "file" => {
                if (files.len() > 1 && !dom.has_attr(node, "multiple"))
                    || files.iter().any(|(_, _, bytes)| bytes.len() > h.config.max_blob_bytes) { return; }
                let previous = self.switch_realm(self.node_frame(node));
                let installed = self.run_edit(events, |cx| {
                    let mark = cx.root_mark();
                    let list = with_host(cx, |vm, h| {
                        let mut objects = Vec::new();
                        for (name, mime, bytes) in files {
                            let mut blob = crate::blob_js::BlobData::new(bytes.to_vec(), &mime);
                            blob.name = Some(name.rsplit(['/', '\\']).next().unwrap_or_default().to_owned());
                            let file = crate::blob_js::alloc_blob(vm, h, blob);
                            vm.temp_roots.push(file);
                            objects.push(file.as_obj().unwrap());
                        }
                        Ok(JsValue::from_obj(crate::blob_js::file_list(vm, h, &objects)))
                    })?;
                    cx.root(list);
                    let result = crate::blob_js::choose_files(cx, node, list);
                    cx.root_reset(mark);
                    result
                });
                self.switch_realm(previous);
                if installed.is_none() || self.host.page.dom.resolve(pending.node).is_none() { return; }
            }
            _ => {
                let Some(raw) = value else { return };
                let value = sanitized(h, node, raw);
                if value.is_empty() || value == control_value(dom, node) { return; }
                assign_value(h, node, value);
            }
        }
        self.control_changed(node, events);
    }
}

#[test]
fn sanitizing_trims_in_place() {
    let (mut dom, _) = Dom::new_document();
    let input = dom.create_element(Namespace::Html, "input");
    let clean = |dom: &Dom, kind: &str, value: String| sanitize(dom.element_data(input).unwrap(), kind, value);
    let typed = String::from(" \t https://t.test/a \u{a0} ");
    let room = typed.as_ptr();
    let url = clean(&dom, "url", typed);
    assert_eq!((url.as_str(), url.as_ptr()), ("https://t.test/a \u{a0}", room), "only ASCII white space goes, without a copy");
    assert_eq!(clean(&dom, "email", " a@t.test\r\n ".into()), "a@t.test");
    assert_eq!(clean(&dom, "url", " \n ".into()), "");
    dom.set_attr(input, "multiple", "");
    assert_eq!(clean(&dom, "email", " a@t.test , b@t.test ,".into()), "a@t.test,b@t.test,");
}
