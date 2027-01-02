#![forbid(unsafe_code)]
//! The `features` argument of `window.open` (HTML §7.2.2.1) and the `BarProp`s it decides.
use crate::js_host::own;
use makepad_js::vm::Vm;
use makepad_js::{JsValue, ObjId, PropFlags};
use makepad_web_types::Size;
use std::collections::HashMap;

/// What the feature string asks of a new window. Sizes and positions are in CSS pixels;
/// `None` keeps the browser's.
#[derive(Clone, Copy, Default)]
pub(crate) struct WindowFeatures {
    pub noopener: bool,
    pub noreferrer: bool,
    pub popup: bool,
    width: Option<i32>,
    height: Option<i32>,
    left: Option<i32>,
    top: Option<i32>,
}

fn separator(c: char) -> bool {
    c.is_ascii_whitespace() || c == '=' || c == ','
}

fn tokenize(features: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut rest = features;
    loop {
        rest = rest.trim_start_matches(separator);
        if rest.is_empty() { return map; }
        let end = rest.find(separator).unwrap_or(rest.len());
        let name = match rest[..end].to_ascii_lowercase().as_str() {
            "screenx" => "left".to_owned(),
            "screeny" => "top".to_owned(),
            "innerwidth" => "width".to_owned(),
            "innerheight" => "height".to_owned(),
            other => other.to_owned(),
        };
        rest = &rest[end..];
        // Up to the `=`; a `,` or another name ends this feature without a value.
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let mut value = "";
        if rest.starts_with('=') {
            rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '=');
            let end = rest.find(separator).unwrap_or(rest.len());
            value = &rest[..end];
            rest = &rest[end..];
        }
        map.insert(name, value.to_ascii_lowercase());
    }
}

/// HTML's rules for parsing integers: a sign and leading digits, whatever follows them.
fn integer(value: &str) -> Option<i32> {
    let value = value.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (sign, digits) = match value.as_bytes().first() {
        Some(b'-') => (-1, &value[1..]),
        Some(b'+') => (1, &value[1..]),
        _ => (1, value),
    };
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    if end == 0 { return None; }
    Some(sign * digits[..end].parse::<i32>().unwrap_or(i32::MAX))
}

fn boolean(value: &str) -> bool {
    matches!(value, "" | "yes" | "true") || integer(value).is_some_and(|n| n != 0)
}

impl WindowFeatures {
    pub(crate) fn parse(features: &str) -> Self {
        let mut map = tokenize(features);
        let noreferrer = map.remove("noreferrer").is_some_and(|v| boolean(&v));
        let noopener = map.remove("noopener").is_some_and(|v| boolean(&v)) || noreferrer;
        let on = |name: &str, default: bool| map.get(name).map_or(default, |v| boolean(v));
        // A window cut off from its opener is never a popup. A `split` request stands in for
        // the other features' heuristic, not for an explicit `popup`.
        let popup = !noopener && !map.is_empty() && match map.get("popup") {
            Some(value) => boolean(value),
            None => !on("split", false) && ((!on("location", false) && !on("toolbar", false)) || !on("menubar", false)
                || !on("resizable", true) || !on("scrollbars", false) || !on("status", false)),
        };
        // A value that is no integer counts as 0.
        let number = |name: &str| map.get(name).map(|v| integer(v).unwrap_or(0));
        // Zero asks for nothing; a negative size is the smallest window, a negative position 0.
        let size = |name: &str| number(name).filter(|&n| n != 0).map(|n| n.max(1));
        let position = |name: &str| number(name).map(|n| n.max(0));
        Self { noopener, noreferrer, popup, width: size("width"), height: size("height"),
            left: position("left"), top: position("top") }
    }

    /// The viewport of the window, for a page of size `page`.
    pub(crate) fn viewport(&self, page: Size) -> Size {
        Size::new(self.width.map_or(page.width, |w| w as f32), self.height.map_or(page.height, |h| h as f32))
    }

    /// Gives a window of this browsing context the size and position asked for.
    pub(crate) fn apply(&self, vm: &mut Vm, window: ObjId) {
        for (value, keys) in [(self.width, ["innerWidth", "outerWidth"]), (self.height, ["innerHeight", "outerHeight"]),
            (self.left, ["screenX", "screenLeft"]), (self.top, ["screenY", "screenTop"])] {
            let Some(value) = value else { continue };
            for key in keys {
                let key = vm.atoms.intern(key);
                vm.delete_own(window, key);
                vm.define_value(window, key, JsValue::number(f64::from(value)), PropFlags::DEFAULT);
            }
        }
    }
}

pub(crate) fn install_bar_interface(vm: &mut Vm, h: &mut crate::js_host::WebHost) {
    let proto = crate::js_host::nonconstructible(vm, h, "BarProp", "");
    crate::js_host::accessor(vm, proto, "visible", Some(|cx, t, _| {
        let Some(bar) = t.as_obj() else { return Err(cx.vm.type_error("Illegal invocation")) };
        let (shown, window) = (own(cx.vm, bar, "__visible"), own(cx.vm, bar, "__window"));
        let closed = crate::frames_nav::window_gone(cx, window)?;
        Ok(JsValue::from_bool(!closed && shown.as_bool() == Some(true)))
    }), None);
}

/// `locationbar`, `menubar` and the other `BarProp`s of one window: all hidden once it is gone.
pub(crate) fn install_bars(vm: &mut Vm, h: &crate::js_host::WebHost, window: ObjId, visible: bool) {
    let mark = vm.temp_roots.len();
    let proto = h.proto(vm, "BarProp");
    let (shown, of) = (vm.atoms.intern("__visible"), vm.atoms.intern("__window"));
    for name in ["locationbar", "menubar", "personalbar", "scrollbars", "statusbar", "toolbar"] {
        let bar = vm.alloc_ordinary(Some(proto));
        vm.temp_roots.push(JsValue::from_obj(bar));
        vm.define_value(bar, shown, JsValue::from_bool(visible), PropFlags::HIDDEN);
        vm.define_value(bar, of, JsValue::from_obj(window), PropFlags::HIDDEN);
        crate::window_attributes::assign(vm, h, window, name, JsValue::from_obj(bar));
    }
    vm.temp_roots.truncate(mark);
}
